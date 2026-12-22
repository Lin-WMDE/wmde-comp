use calloop::LoopHandle;
use focus::target::WindowGroup;
use grabs::{MenuAlignment, SeatMoveGrabState};
use indexmap::IndexMap;
use layout::TilingExceptions;
use std::{
    collections::HashMap,
    sync::{Mutex, atomic::Ordering},
    thread,
    time::{Duration, Instant},
};
use wayland_backend::server::ClientId;

use crate::{
    shell::{
        element::CosmicStack, focus::FocusTarget, grabs::fullscreen_items,
        layout::tiling::PlaceholderType,
    },
    utils,
    wayland::{
        handlers::data_device::{self, get_dnd_icon},
        protocols::{
            session_lock_layer::layer_show_on_lock,
            workspace::{State as WState, WorkspaceCapabilities},
        },
    },
};
use cosmic_comp_config::{
    AppearanceConfig, TileBehavior, ZoomConfig, ZoomMovement,
    workspace::{PinnedWorkspace, WorkspaceLayout, WorkspaceMode},
};
use cosmic_config::ConfigSet;
use cosmic_protocols::workspace::v2::server::zcosmic_workspace_handle_v2::TilingState;
use cosmic_settings_config::shortcuts::action::{Direction, FocusDirection, ResizeDirection};
use cosmic_settings_config::{shortcuts, window_rules::ApplicationException};
use keyframe::{ease, functions::EaseInOutCubic};
use smallvec::{SmallVec, smallvec};
use smithay::{
    backend::{
        input::{TabletToolDescriptor, TouchSlot},
        renderer::element::RenderElementStates,
    },
    desktop::{
        LayerSurface, PopupKind, WindowSurface, WindowSurfaceType, find_popup_root_surface,
        layer_map_for_output,
        space::SpaceElement,
        utils::{
            OutputPresentationFeedback, surface_presentation_feedback_flags_from_states,
            surface_primary_scanout_output, take_presentation_feedback_surface_tree,
        },
    },
    input::{
        Seat,
        pointer::{
            CursorImageStatus, CursorImageSurfaceData, Focus, GrabStartData as PointerGrabStartData,
        },
        tablet::{TabletSeatTrait, tool::GrabTrigger as TabletGrabTrigger},
    },
    output::{Output, WeakOutput},
    reexports::{
        wayland_protocols::ext::session_lock::v1::server::ext_session_lock_v1::ExtSessionLockV1,
        wayland_server::{Client, protocol::wl_surface::WlSurface},
    },
    utils::{IsAlive, Logical, Point, Rectangle, Serial, Size},
    wayland::{
        compositor::{SurfaceAttributes, get_parent, with_states},
        seat::WaylandFocus,
        session_lock::LockSurface,
        shell::{
            wlr_layer::{KeyboardInteractivity, Layer, LayerSurfaceCachedState},
            xdg::{XDG_POPUP_ROLE, XdgPopupSurfaceData},
        },
        xdg_activation::XdgActivationState,
        xwayland_keyboard_grab::XWaylandKeyboardGrab,
    },
    xwayland::X11Surface,
};
use tracing::error;

use crate::{
    backend::render::animations::spring::{Spring, SpringParams},
    config::Config,
    utils::{prelude::*, quirks::WORKSPACE_OVERVIEW_NAMESPACE},
    wayland::{
        handlers::{
            toplevel_management::minimize_rectangle, xdg_activation::ActivationContext,
            xdg_shell::popup::get_popup_toplevel,
        },
        protocols::{
            toplevel_info::{
                ToplevelInfoState, toplevel_enter_output, toplevel_enter_workspace,
                toplevel_leave_output, toplevel_leave_workspace,
            },
            workspace::{
                WorkspaceGroupHandle, WorkspaceHandle, WorkspaceState, WorkspaceUpdateGuard,
            },
        },
    },
};

pub mod element;
pub mod focus;
pub mod grabs;
pub mod layout;
mod seats;
// WMDE: the Alt+Tab window switcher.
pub mod switcher;
mod workspace;
pub mod zoom;
pub use self::element::{CosmicMapped, CosmicMappedRenderElement, CosmicSurface};
pub use self::seats::*;
pub use self::workspace::*;
use self::zoom::{OutputZoomState, ZoomState};

use self::{
    element::{
        CosmicWindow, MaximizedState, resize_indicator::ResizeIndicator,
        swap_indicator::SwapIndicator,
    },
    focus::target::{KeyboardFocusTarget, PointerFocusTarget},
    grabs::{
        GrabStartData, Item, MenuGrab, MoveGrab, ReleaseMode, ResizeEdge, ResizeGrab, tab_items,
        window_items,
    },
    layout::{
        floating::{FloatingLayout, ResizeState},
        tiling::{NodeDesc, ResizeForkGrab, TilingLayout},
    },
};

const ANIMATION_DURATION: Duration = Duration::from_millis(200);
const GESTURE_MAX_LENGTH: f64 = 150.0;
const GESTURE_POSITION_THRESHOLD: f64 = 0.5;
const GESTURE_VELOCITY_THRESHOLD: f64 = 0.02;
const MOVE_GRAB_Y_OFFSET: f64 = 16.;
const ACTIVATION_TOKEN_EXPIRE_TIME: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub enum Trigger {
    KeyboardSwap(shortcuts::Binding, NodeDesc),
    KeyboardMove(shortcuts::Modifiers),
    Pointer(u32),
    Touch(TouchSlot),
    Tool(TabletToolDescriptor, TabletGrabTrigger),
}

#[derive(Debug, Clone)]
pub enum OverviewMode {
    None,
    Started(Trigger, Instant),
    Active(Trigger),
    Ended(Option<Trigger>, Instant),
}

impl OverviewMode {
    pub fn alpha(&self) -> Option<f32> {
        match self {
            OverviewMode::Started(_, start) => {
                let percentage = Instant::now().duration_since(*start).as_millis() as f32
                    / ANIMATION_DURATION.as_millis() as f32;
                Some(ease(EaseInOutCubic, 0.0, 1.0, percentage))
            }
            OverviewMode::Active(_) => Some(1.0),
            OverviewMode::Ended(_, end) => {
                let percentage = Instant::now().duration_since(*end).as_millis() as f32
                    / ANIMATION_DURATION.as_millis() as f32;
                if percentage < 1.0 {
                    Some(ease(EaseInOutCubic, 1.0, 0.0, percentage))
                } else {
                    None
                }
            }
            OverviewMode::None => None,
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(self, OverviewMode::Started(_, _) | OverviewMode::Active(_))
    }

    pub fn active_trigger(&self) -> Option<&Trigger> {
        if let OverviewMode::Started(trigger, _) | OverviewMode::Active(trigger) = self {
            Some(trigger)
        } else {
            None
        }
    }

    pub fn trigger(&self) -> Option<&Trigger> {
        self.active_trigger().or({
            if let OverviewMode::Ended(trigger, _) = self {
                trigger.as_ref()
            } else {
                None
            }
        })
    }
}

#[derive(Debug, Clone)]
pub enum ResizeMode {
    None,
    Started(shortcuts::Binding, Instant, ResizeDirection),
    Active(shortcuts::Binding, ResizeDirection),
    Ended(Instant, ResizeDirection),
}

impl ResizeMode {
    pub fn alpha(&self) -> Option<f32> {
        match self {
            ResizeMode::Started(_, start, _) => {
                let percentage = Instant::now().duration_since(*start).as_millis() as f32
                    / ANIMATION_DURATION.as_millis() as f32;
                Some(ease(EaseInOutCubic, 0.0, 1.0, percentage))
            }
            ResizeMode::Active(_, _) => Some(1.0),
            ResizeMode::Ended(end, _) => {
                let percentage = Instant::now().duration_since(*end).as_millis() as f32
                    / ANIMATION_DURATION.as_millis() as f32;
                if percentage < 1.0 {
                    Some(ease(EaseInOutCubic, 1.0, 0.0, percentage))
                } else {
                    None
                }
            }
            ResizeMode::None => None,
        }
    }

    pub fn active_binding(&self) -> Option<&shortcuts::Binding> {
        if let ResizeMode::Started(binding, _, _) | ResizeMode::Active(binding, _) = self {
            Some(binding)
        } else {
            None
        }
    }

    pub fn active_direction(&self) -> Option<ResizeDirection> {
        if let ResizeMode::Started(_, _, direction) | ResizeMode::Active(_, direction) = self {
            Some(*direction)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ActivationKey {
    Wayland(WlSurface),
    X11(u32),
}

impl From<&CosmicSurface> for ActivationKey {
    fn from(value: &CosmicSurface) -> Self {
        match value.0.underlying_surface() {
            WindowSurface::Wayland(toplevel) => {
                ActivationKey::Wayland(toplevel.wl_surface().clone())
            }
            WindowSurface::X11(s) => ActivationKey::X11(s.window_id()),
        }
    }
}

#[derive(Debug)]
pub struct PendingWindow {
    pub surface: CosmicSurface,
    pub seat: Seat<State>,
    pub fullscreen: Option<Output>,
    pub minimized: bool,
    pub maximized: bool,
    pub sticky: bool,
}

#[derive(Debug)]
struct PendingFocusOverride {
    surface: CosmicSurface,
    seat: Seat<State>,
}

#[derive(Debug)]
pub struct PendingLayer {
    pub surface: LayerSurface,
    pub seat: Seat<State>,
    pub output: Output,
}

#[derive(Debug)]
pub struct Shell {
    pub workspaces: Workspaces,

    // Can't make this into a HashSet. See https://github.com/pop-os/cosmic-comp/pull/1902
    pub pending_windows: Vec<PendingWindow>,
    pub pending_layers: Vec<PendingLayer>,
    pub pending_activations: HashMap<ActivationKey, ActivationContext>,
    pub override_redirect_windows: Vec<X11Surface>,
    pub session_lock: Option<SessionLock>,
    pub seats: Seats,
    pub previous_workspace_idx: Option<(Serial, WeakOutput, usize)>,
    // Native alt-tab cycle state: an MRU-ordered window snapshot frozen for the
    // duration of a modifier hold. Built on the first Tab, walked by locating the
    // current focus within it, and cleared when the base modifier (Alt/Super) releases.
    pub alt_tab: Option<Vec<FocusTarget>>,
    // WMDE: the open window switcher, see `shell::switcher`. `alt_tab` above serves its
    // `None` style, which keeps the switcher off the screen.
    pub switcher: Option<switcher::Session>,
    /// WMDE: a finished switcher session whose closing animation still runs.
    pub switcher_closing: Option<switcher::Session>,
    pub xwayland_keyboard_grab: Option<XWaylandKeyboardGrab<State>>,

    theme: cosmic::Theme,
    pub active_hint: bool,
    /// WMDE: shadow settings of each panel, by panel name - the namespace of its layer
    /// surface. Kept up to date by `config::panel_shadows::watch`.
    pub panel_shadows: HashMap<String, crate::config::panel_shadows::PanelShadow>,
    overview_mode: OverviewMode,
    swap_indicator: Option<SwapIndicator>,
    resize_mode: ResizeMode,
    resize_state: Option<(
        KeyboardFocusTarget,
        ResizeDirection,
        ResizeEdge,
        i32,
        usize,
        Output,
    )>,
    resize_indicator: Option<ResizeIndicator>,
    zoom_state: Option<ZoomState>,
    appearance_conf: AppearanceConfig,
    tiling_exceptions: TilingExceptions,
    pending_focus_overrides: Vec<PendingFocusOverride>,

    #[cfg(feature = "debug")]
    pub debug_active: bool,
}

#[derive(Debug)]
pub struct SessionLock {
    /// The client that holds the lock, or `None` when the compositor locked the session
    /// itself because logind asked for a lock and no client answered - see
    /// `crate::dbus::logind::session_lock_task`. A lock with no client draws nothing, which
    /// renders as a blank output, and focus_target_is_valid() lets nothing take focus: under a
    /// lock it admits only lock surfaces and layers marked through
    /// `cosmic-session-lock-layer-v1`, and no client can mark one (`State::new` hides that
    /// global from every client).
    pub ext_session_lock: Option<ExtSessionLockV1>,
    pub surfaces: HashMap<Output, LockSurface>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModalBehavior {
    /// Reject the request and shake the dialog if the window has a modal child.
    Block,
    /// Apply the request regardless of modal children.
    Ignore,
}

#[derive(Debug, Clone, Copy)]
pub enum WorkspaceDelta {
    Shortcut(Instant),
    Gesture {
        percentage: f64,
        forward: bool,
    },
    GestureEnd {
        start: Instant,
        spring: Spring,
        forward: bool,
    },
    // InvalidGesture(f64), TODO
    // InvalidGestureEnd(Instant, Spring), TODO
}

impl WorkspaceDelta {
    pub fn new_gesture(forward: bool) -> Self {
        WorkspaceDelta::Gesture {
            percentage: 0.0,
            forward,
        }
    }

    pub fn new_gesture_end(delta: f64, velocity: f64, forward: bool) -> Self {
        let params: SpringParams = SpringParams::new(1.0, 1000.0, 0.0001);
        WorkspaceDelta::GestureEnd {
            start: Instant::now(),
            forward,
            spring: Spring {
                from: delta,
                to: 1.0,
                initial_velocity: velocity,
                params,
            },
        }
    }

    pub fn new_shortcut() -> Self {
        WorkspaceDelta::Shortcut(Instant::now())
    }

    pub fn is_animating(&self) -> bool {
        matches!(
            self,
            WorkspaceDelta::Shortcut(_) | WorkspaceDelta::GestureEnd { .. }
        )
    }
}

#[derive(Debug)]
pub struct WorkspaceSet {
    previously_active: Option<(usize, WorkspaceDelta)>,
    pub active: usize,
    pub group: WorkspaceGroupHandle,
    tiling_enabled: bool,
    output: Output,
    theme: cosmic::Theme,
    appearance: AppearanceConfig,
    pub sticky_layer: FloatingLayout,
    pub minimized_windows: Vec<MinimizedWindow>,
    pub workspaces: Vec<Workspace>,
}

fn create_workspace(
    state: &mut WorkspaceUpdateGuard<'_, State>,
    output: &Output,
    group_handle: &WorkspaceGroupHandle,
    active: bool,
    tiling: bool,
    theme: cosmic::Theme,
    appearance: AppearanceConfig,
) -> Workspace {
    let workspace_handle = state
        .create_workspace(
            group_handle,
            if tiling {
                TilingState::TilingEnabled
            } else {
                TilingState::FloatingOnly
            },
            // TODO Set id for persistent workspaces
            None,
        )
        .unwrap();
    if active {
        state.add_workspace_state(&workspace_handle, WState::Active);
    }
    state.set_workspace_capabilities(
        &workspace_handle,
        WorkspaceCapabilities::Activate
            | WorkspaceCapabilities::SetTilingState
            | WorkspaceCapabilities::Pin
            | WorkspaceCapabilities::Move,
    );
    Workspace::new(
        workspace_handle,
        output.clone(),
        tiling,
        theme.clone(),
        appearance,
    )
}

fn create_workspace_from_pinned(
    pinned: &PinnedWorkspace,
    state: &mut WorkspaceUpdateGuard<'_, State>,
    output: &Output,
    group_handle: &WorkspaceGroupHandle,
    active: bool,
    theme: cosmic::Theme,
    appearance: AppearanceConfig,
) -> Workspace {
    let workspace_handle = state
        .create_workspace(
            group_handle,
            if pinned.tiling_enabled {
                TilingState::TilingEnabled
            } else {
                TilingState::FloatingOnly
            },
            pinned.id.clone(),
        )
        .unwrap();
    state.add_workspace_state(&workspace_handle, WState::Pinned);
    if active {
        state.add_workspace_state(&workspace_handle, WState::Active);
    }
    state.set_workspace_capabilities(
        &workspace_handle,
        WorkspaceCapabilities::Activate
            | WorkspaceCapabilities::SetTilingState
            | WorkspaceCapabilities::Pin
            | WorkspaceCapabilities::Move,
    );

    if let Some(ref name) = pinned.name {
        state.set_workspace_name(&workspace_handle, name);
    }

    Workspace::from_pinned(
        pinned,
        workspace_handle,
        output.clone(),
        theme.clone(),
        appearance,
    )
}

/* We will probably need this again at some point
fn merge_workspaces(
    mut workspace: Workspace,
    into: &mut Workspace,
    workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    toplevel_info_state: &mut ToplevelInfoState<State, CosmicSurface>,
) {
    if into.fullscreen.is_some() {
        // Don't handle the returned original workspace, for this nieche case.
        let _ = workspace.remove_fullscreen();
    }

    for element in workspace.mapped() {
        // fixup toplevel state
        for (toplevel, _) in element.windows() {
            toplevel_info_state.toplevel_leave_workspace(&toplevel, &workspace.handle);
            toplevel_info_state.toplevel_enter_workspace(&toplevel, &into.handle);
        }
    }
    // TODO: merge minimized windows
    into.tiling_layer.merge(workspace.tiling_layer);
    into.floating_layer.merge(workspace.floating_layer);
    workspace_state.remove_workspace(workspace.handle);
}
*/

impl WorkspaceSet {
    fn new(
        state: &mut WorkspaceUpdateGuard<'_, State>,
        output: &Output,
        tiling_enabled: bool,
        theme: &cosmic::Theme,
        appearance: AppearanceConfig,
    ) -> WorkspaceSet {
        let group_handle = state.create_workspace_group();
        let sticky_layer = FloatingLayout::new(theme.clone(), appearance, output);

        WorkspaceSet {
            previously_active: None,
            active: 0,
            group: group_handle,
            tiling_enabled,
            theme: theme.clone(),
            sticky_layer,
            minimized_windows: Vec::new(),
            workspaces: Vec::new(),
            output: output.clone(),
            appearance,
        }
    }

    fn refresh_focus_stacks(&mut self) {
        for workspace in &mut self.workspaces {
            workspace.refresh_focus_stack();
        }
    }

    fn activate(
        &mut self,
        idx: usize,
        workspace_delta: WorkspaceDelta,
        state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Result<bool, InvalidWorkspaceIndex> {
        if idx >= self.workspaces.len() {
            return Err(InvalidWorkspaceIndex);
        }

        // Animate if workspaces overview isn't open
        let layer_map = layer_map_for_output(&self.output);
        let animate = !layer_map
            .layers()
            .any(|l| l.namespace() == WORKSPACE_OVERVIEW_NAMESPACE);

        if self.active != idx {
            let old_active = self.active;
            state.remove_workspace_state(&self.workspaces[old_active].handle, WState::Active);
            state.remove_workspace_state(&self.workspaces[old_active].handle, WState::Urgent);
            state.remove_workspace_state(&self.workspaces[idx].handle, WState::Urgent);
            state.add_workspace_state(&self.workspaces[idx].handle, WState::Active);
            self.previously_active = if animate {
                Some((old_active, workspace_delta))
            } else {
                None
            };
            self.active = idx;
            Ok(true)
        } else {
            // snap to workspace, when in between workspaces due to swipe gesture
            if let Some((p_idx, p_delta)) = self.previously_active {
                if matches!(p_delta, WorkspaceDelta::Gesture { .. })
                    && matches!(workspace_delta, WorkspaceDelta::GestureEnd { .. })
                {
                    self.previously_active = Some((p_idx, workspace_delta));
                } else {
                    self.previously_active = None;
                }
                return Ok(true);
            }
            Ok(false)
        }
    }

    fn activate_previous(
        &mut self,
        workspace_delta: WorkspaceDelta,
        state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Result<bool, InvalidWorkspaceIndex> {
        if let Some((idx, _)) = self.previously_active {
            return self.activate(idx, workspace_delta, state);
        }
        Err(InvalidWorkspaceIndex)
    }

    fn update_workspace_delta(&mut self, delta: f64, forward: bool) {
        let easing = delta.clamp(0.0, GESTURE_MAX_LENGTH).abs() / GESTURE_MAX_LENGTH;
        if let Some((idx, _)) = self.previously_active {
            self.previously_active = Some((
                idx,
                WorkspaceDelta::Gesture {
                    percentage: easing,
                    forward,
                },
            ));
        }
    }

    fn set_output(&mut self, new_output: &Output, explicit: bool) {
        self.sticky_layer.set_output(new_output);
        for window in self.sticky_layer.windows() {
            toplevel_leave_output(&window, &self.output);
            toplevel_enter_output(&window, new_output);
        }
        for workspace in &mut self.workspaces {
            workspace.set_output(new_output, explicit);
        }
        self.output = new_output.clone();
    }

    fn refresh(&mut self) {
        if let Some((_, start)) = self.previously_active {
            match start {
                WorkspaceDelta::Shortcut(st) => {
                    if Instant::now().duration_since(st).as_millis() as f32
                        >= ANIMATION_DURATION.as_millis() as f32
                    {
                        self.previously_active = None;
                    }
                }
                WorkspaceDelta::GestureEnd { start, spring, .. } => {
                    if Instant::now().duration_since(start).as_millis()
                        > spring.duration().as_millis()
                    {
                        self.previously_active = None;
                    }
                }
                _ => {}
            }
        } else {
            self.workspaces[self.active].refresh();
        }
        self.sticky_layer.refresh();
        self.refresh_focus_stacks();
    }

    fn add_empty_workspace(&mut self, state: &mut WorkspaceUpdateGuard<State>) {
        let workspace = create_workspace(
            state,
            &self.output,
            &self.group,
            false,
            self.tiling_enabled,
            self.theme.clone(),
            self.appearance,
        );
        workspace_set_idx(
            state,
            self.workspaces.len() as u8 + 1,
            &workspace.handle,
            workspace.name.as_deref(),
            // this method is only used by code paths related to dynamic workspaces, so this should be fine
        );
        self.workspaces.push(workspace);
    }

    fn ensure_last_empty(
        &mut self,
        state: &mut WorkspaceUpdateGuard<State>,
        xdg_activation_state: &XdgActivationState,
    ) {
        // add empty at the end, if necessary
        if self
            .workspaces
            .last()
            .is_none_or(|last| !last.is_empty() || last.pinned)
        {
            self.add_empty_workspace(state);
        }

        // remove other empty workspaces
        let len = self.workspaces.len();
        let kept: Vec<bool> = self
            .workspaces
            .iter()
            .enumerate()
            .map(|(i, workspace)| {
                let previous_is_empty = i > 0
                    && self
                        .workspaces
                        .get(i - 1)
                        .is_some_and(|w| w.is_empty() && !w.pinned);
                let keep = if workspace.can_auto_remove(xdg_activation_state) {
                    // Keep empty workspace if it's active, or it's the last workspace,
                    // and the previous worspace is not both active and empty.
                    i == self.active
                        || (i == len - 1 && !(i == self.active + 1 && previous_is_empty))
                } else {
                    true
                };
                if !keep {
                    state.remove_workspace(workspace.handle);
                }
                keep
            })
            .collect();

        let mut iter = kept.iter();
        self.workspaces.retain(|_| *iter.next().unwrap());
        self.active -= kept
            .iter()
            .take(self.active + 1)
            .filter(|kept| !**kept)
            .count();

        if kept.iter().any(|val| !(*val)) {
            self.update_workspace_idxs(state);
        }
    }

    fn update_workspace_idxs(&self, state: &mut WorkspaceUpdateGuard<'_, State>) {
        for (i, workspace) in self.workspaces.iter().enumerate() {
            workspace_set_idx(
                state,
                i as u8 + 1,
                &workspace.handle,
                workspace.name.as_deref(),
            );
        }
    }

    fn post_remove_workspace(
        &mut self,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        previous_active_handle: &WorkspaceHandle,
    ) {
        if self.workspaces.is_empty() {
            self.add_empty_workspace(workspace_state);
        }
        self.update_workspace_idxs(workspace_state);
        self.active = self
            .workspaces
            .iter()
            .position(|w| w.handle == *previous_active_handle)
            .unwrap_or_else(|| {
                let idx = self.workspaces.len() - 1;
                let workspace = &self.workspaces[idx];
                workspace_state.add_workspace_state(&workspace.handle, WState::Active);
                idx
            });
    }

    // Remove a workspace from the set, and return it, for adding to a different
    // workspace set
    fn remove_workspace(
        &mut self,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        handle: &WorkspaceHandle,
    ) -> Option<Workspace> {
        let previous_active_handle = self.workspaces[self.active].handle;
        let idx = self.workspaces.iter().position(|w| w.handle == *handle)?;
        let workspace = self.workspaces.remove(idx);
        self.post_remove_workspace(workspace_state, &previous_active_handle);
        Some(workspace)
    }

    // Remove all workspaces matched by the callback from the set
    fn remove_workspaces(
        &mut self,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        cb: impl Fn(&Workspace) -> bool,
    ) -> Vec<Workspace> {
        let previous_active_handle = self.workspaces[self.active].handle;
        let (prefers, doesnt) = self.workspaces.drain(..).partition(cb);
        self.workspaces = doesnt;
        self.post_remove_workspace(workspace_state, &previous_active_handle);
        prefers
    }

    pub fn surface_geometry_offset_from_toplevel(
        &self,
        surface: &WlSurface,
    ) -> Option<(Rectangle<i32, Local>, Point<i32, Logical>)> {
        let mut root = surface.clone();

        while let Some(parent) = get_parent(&root) {
            root = parent;
        }

        while smithay::wayland::compositor::get_role(&root) == Some(XDG_POPUP_ROLE) {
            let parent = with_states(&root, |states| {
                states
                    .data_map
                    .get::<XdgPopupSurfaceData>()
                    .and_then(|m| m.lock().unwrap().parent.as_ref().cloned())
            });
            if let Some(parent) = parent {
                root = parent;
            } else {
                break;
            }
        }

        self.sticky_layer
            .mapped()
            .find(|w| {
                w.windows()
                    .any(|(w, _)| w.wl_surface().as_deref() == Some(&root))
            })
            .and_then(|w| {
                self.sticky_layer
                    .element_geometry(w)
                    .zip(w.surface_offset(surface))
            })
            .or_else(|| {
                self.workspaces.iter().find_map(|workspace| {
                    workspace
                        .get_fullscreen_surfaces()
                        .find_map(|fs| {
                            (fs.surface.wl_surface().as_deref() == Some(&root))
                                .then(|| {
                                    fs.surface.surface_offset(surface).map(|offset| {
                                        (workspace.fullscreen_geometry_for(fs), offset)
                                    })
                                })
                                .flatten()
                        })
                        .or_else(|| {
                            workspace.mapped().find_map(|w| {
                                w.windows()
                                    .any(|(w, _)| w.wl_surface().as_deref() == Some(&root))
                                    .then(|| {
                                        workspace.element_geometry(w).zip(w.surface_offset(surface))
                                    })
                                    .flatten()
                            })
                        })
                })
            })
            .or_else(|| {
                layer_map_for_output(&self.output).layers().find_map(|l| {
                    (l.wl_surface() == &root)
                        .then(|| {
                            CosmicSurface::surface_tree_offset(l.wl_surface(), surface)
                                .map(|offset| (l.geometry().as_local(), offset))
                        })
                        .flatten()
                })
            })
    }
}

#[derive(Debug)]
pub struct Workspaces {
    pub sets: IndexMap<Output, WorkspaceSet>,
    backup_set: Option<WorkspaceSet>,
    pub layout: WorkspaceLayout,
    mode: WorkspaceMode,
    autotile: bool,
    autotile_behavior: TileBehavior,
    theme: cosmic::Theme,
    appearance: AppearanceConfig,
    // Persisted workspace to add on first `output_add`
    persisted_workspaces: Vec<PinnedWorkspace>,
}

impl Workspaces {
    pub fn new(config: &Config, theme: cosmic::Theme) -> Workspaces {
        Workspaces {
            sets: IndexMap::new(),
            backup_set: None,
            layout: config.cosmic_conf.workspaces.workspace_layout,
            mode: config.cosmic_conf.workspaces.workspace_mode,
            autotile: config.cosmic_conf.autotile,
            autotile_behavior: config.cosmic_conf.autotile_behavior,
            theme,
            appearance: config.cosmic_conf.appearance_settings,
            persisted_workspaces: config.cosmic_conf.pinned_workspaces.clone(),
        }
    }

    pub fn add_output(
        &mut self,
        output: &Output,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) {
        if self.sets.contains_key(output) {
            return;
        }

        let mut set = self
            .backup_set
            .take()
            .map(|mut set| {
                set.set_output(output, false);
                set
            })
            .unwrap_or_else(|| {
                WorkspaceSet::new(
                    workspace_state,
                    output,
                    self.autotile,
                    &self.theme,
                    self.appearance,
                )
            });
        workspace_state.add_group_output(&set.group, output);

        // If this is the first output added, create workspaces for pinned workspaces from config
        for pinned in std::mem::take(&mut self.persisted_workspaces) {
            let workspace = create_workspace_from_pinned(
                &pinned,
                workspace_state,
                output,
                &set.group,
                false,
                self.theme.clone(),
                self.appearance,
            );
            set.workspaces.push(workspace);
        }

        // Remove workspaces that prefer this output from other sets
        let mut moved_workspaces = self
            .sets
            .values_mut()
            .flat_map(|other_set| {
                other_set.remove_workspaces(workspace_state, |w| w.prefers_output(output))
            })
            .collect::<Vec<_>>();

        // Add `moved_workspaces` to set, and update output and index of workspaces
        for workspace in &mut moved_workspaces {
            workspace_state.remove_workspace_state(&workspace.handle, WState::Active);
            workspace_state.move_workspace_to_group(set.group, workspace.handle);
        }
        set.workspaces.extend(moved_workspaces);
        if set.workspaces.is_empty() {
            set.add_empty_workspace(workspace_state);
        }
        set.update_workspace_idxs(workspace_state);
        for (i, workspace) in set.workspaces.iter_mut().enumerate() {
            workspace.set_output(output, false);
            workspace.refresh();
            if i == set.active {
                workspace_state.add_workspace_state(&workspace.handle, WState::Active);
            }
        }
        self.sets.insert(output.clone(), set);
    }

    pub fn remove_output<'a>(
        &mut self,
        output: &Output,
        seats: impl Iterator<Item = &'a Seat<State>>,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        xdg_activation_state: &XdgActivationState,
    ) {
        if !self.sets.contains_key(output) {
            return;
        }

        if let Some(set) = self.sets.shift_remove(output) {
            {
                let map = layer_map_for_output(output);
                for surface in map.layers() {
                    surface.layer_surface().send_close();
                }
            }

            // TODO: Heuristic which output to move to.
            // It is supposed to be the *most* internal, we just pick the first one for now
            // and hope enumeration order works in our favor.
            let new_output = self.sets.get_index(0).map(|(o, _)| o.clone());
            if let Some(new_output) = new_output {
                for seat in seats {
                    if &seat.active_output() == output {
                        seat.set_active_output(&new_output);
                    }
                    if seat.focused_output().as_ref() == Some(output) {
                        seat.set_focused_output(None);
                    }
                }

                let new_set = self.sets.get_mut(&new_output).unwrap();
                let workspace_group = new_set.group;
                for (i, mut workspace) in set.workspaces.into_iter().enumerate() {
                    if workspace.can_auto_remove(xdg_activation_state) {
                        workspace_state.remove_workspace(workspace.handle);
                    } else {
                        // update workspace protocol state
                        workspace_state.remove_workspace_state(&workspace.handle, WState::Active);
                        workspace_state.move_workspace_to_group(workspace_group, workspace.handle);

                        // update mapping
                        workspace.set_output(&new_output, false);
                        workspace.refresh();
                        new_set.workspaces.push(workspace);

                        // If workspace was active, and the new set's active workspace is empty, make this workspace
                        // active on the new set. Instead of leaving an empty workspace active, and a previously active
                        // workspace hidden.
                        if i == set.active && new_set.workspaces[new_set.active].is_empty() {
                            workspace_state.remove_workspace_state(
                                &new_set.workspaces[new_set.active].handle,
                                WState::Active,
                            );
                            new_set.active = new_set.workspaces.len() - 1;
                            workspace_state.add_workspace_state(
                                &new_set.workspaces[new_set.active].handle,
                                WState::Active,
                            );
                        }
                    }
                }

                for window in set.sticky_layer.mapped() {
                    for (surface, _) in window.windows() {
                        toplevel_leave_output(&surface, output);
                        toplevel_enter_output(&surface, &new_output);
                    }
                }
                new_set.sticky_layer.merge(set.sticky_layer);
                for window in set.minimized_windows.iter() {
                    for surface in window.windows() {
                        toplevel_leave_output(&surface, output);
                        toplevel_enter_output(&surface, &new_output);
                    }
                }
                new_set.minimized_windows.extend(set.minimized_windows);

                if self.mode == WorkspaceMode::OutputBound {
                    workspace_state.remove_workspace_group(set.group);
                } else {
                    workspace_state.remove_group_output(&workspace_group, output);
                }
            } else {
                workspace_state.remove_group_output(&set.group, output);
                self.backup_set = Some(set);
            }

            self.refresh(workspace_state, xdg_activation_state)
        }
    }

    // Move workspace from one output to another, explicitly by the user
    pub fn migrate_workspace(
        &mut self,
        from: &Output,
        to: &Output,
        handle: &WorkspaceHandle,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) {
        // If workspaces span across outputs, they can't be moved to a different output
        if self.mode == WorkspaceMode::Global {
            return;
        }

        if !self.sets.contains_key(to) || from == to {
            return;
        }

        if let Some(mut workspace) = self
            .sets
            .get_mut(from)
            .and_then(|set| set.remove_workspace(workspace_state, handle))
        {
            let new_set = self.sets.get_mut(to).unwrap();
            workspace_state.remove_workspace_state(&workspace.handle, WState::Active);
            workspace_state.move_workspace_to_group(new_set.group, workspace.handle);
            workspace.set_output(to, true);
            workspace.refresh();
            new_set.workspaces.insert(new_set.active + 1, workspace);
            new_set.update_workspace_idxs(workspace_state);
        }
    }

    // Move a workspace before/after a different workspace
    pub fn move_workspace(
        &mut self,
        handle: &WorkspaceHandle,
        other_handle: &WorkspaceHandle,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        after: bool,
    ) {
        if handle == other_handle {
            return;
        }

        let (Some(old_output), Some(new_output)) = (
            self.space_for_handle(handle).map(|w| w.output.clone()),
            self.space_for_handle(other_handle)
                .map(|w| w.output.clone()),
        ) else {
            return;
        };

        match self.mode {
            WorkspaceMode::OutputBound => {
                // Check which workspace is active on the new set; before removing from the
                // old set in cause we're moving an active workspace within the same set.
                let new_set = &mut self.sets[&new_output];
                let previous_active_handle = new_set.workspaces[new_set.active].handle;

                // Remove workspace from old set
                let old_set = &mut self.sets[&old_output];
                let mut workspace = if new_output != old_output {
                    old_set.remove_workspace(workspace_state, handle).unwrap()
                } else {
                    // If set is the same, just remove it here without adding empty workspace,
                    // updating `active`, etc.
                    let idx = old_set
                        .workspaces
                        .iter()
                        .position(|w| w.handle == *handle)
                        .unwrap();
                    old_set.workspaces.remove(idx)
                };

                let new_set = &mut self.sets[&new_output];

                if new_output != old_output {
                    workspace_state.remove_workspace_state(&workspace.handle, WState::Active);
                    workspace_state.move_workspace_to_group(new_set.group, workspace.handle);
                    workspace.set_output(&new_output, true);
                    workspace.refresh();
                }

                // Insert workspace into new set, relative to `other_handle`
                let idx = new_set
                    .workspaces
                    .iter()
                    .position(|w| w.handle == *other_handle)
                    .unwrap();
                let insert_idx = if after { idx + 1 } else { idx };
                new_set.workspaces.insert(insert_idx, workspace);

                new_set.active = new_set
                    .workspaces
                    .iter()
                    .position(|w| w.handle == previous_active_handle)
                    .unwrap();

                new_set.update_workspace_idxs(workspace_state);
            }
            WorkspaceMode::Global => {
                let old_set = &mut self.sets[&old_output];
                let old_idx = old_set
                    .workspaces
                    .iter()
                    .position(|w| w.handle == *handle)
                    .unwrap();

                let new_set = &mut self.sets[&new_output];
                let other_idx = new_set
                    .workspaces
                    .iter()
                    .position(|w| w.handle == *other_handle)
                    .unwrap();

                // Move workspace at given index on every output
                for set in self.sets.values_mut() {
                    if old_idx < set.workspaces.len() && other_idx < set.workspaces.len() {
                        let previous_active_handle = set.workspaces[set.active].handle;

                        if other_idx > old_idx {
                            let insert_idx = if after { other_idx } else { other_idx - 1 };
                            set.workspaces[old_idx..=insert_idx].rotate_left(1);
                        } else {
                            let insert_idx = if after { other_idx + 1 } else { other_idx };
                            set.workspaces[insert_idx..=old_idx].rotate_right(1);
                        }

                        set.active = set
                            .workspaces
                            .iter()
                            .position(|w| w.handle == previous_active_handle)
                            .unwrap();

                        set.update_workspace_idxs(workspace_state);
                    }
                }
            }
        }
    }

    pub fn update_config(
        &mut self,
        config: &Config,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        xdg_activation_state: &XdgActivationState,
    ) {
        let old_mode = self.mode;
        self.mode = config.cosmic_conf.workspaces.workspace_mode;
        self.layout = config.cosmic_conf.workspaces.workspace_layout;
        self.appearance = config.cosmic_conf.appearance_settings;

        for set in self.sets.values_mut() {
            set.appearance = self.appearance;
            set.sticky_layer.appearance = self.appearance;
            for workspace in set.workspaces.iter_mut() {
                workspace.floating_layer.appearance = self.appearance;
                workspace.tiling_layer.appearance = self.appearance;
            }
        }

        if self.sets.len() <= 1 {
            return;
        }

        match (old_mode, self.mode) {
            (WorkspaceMode::Global, WorkspaceMode::OutputBound) => {
                // We basically just unlink the existing spaces, so nothing needs to be updated
            }
            (WorkspaceMode::OutputBound, WorkspaceMode::Global) => {
                // lets construct an iterator of all the pairs of workspaces we have to "merge"
                let mut pairs = Vec::new();
                if let Some(max) = self.sets.values().map(|set| set.workspaces.len()).max() {
                    let offset = self.sets.values().map(|set| set.active).max().unwrap();
                    for i in 0..max {
                        pairs.push(
                            self.sets
                                .values()
                                .map(|set| {
                                    let idx = set.active as isize + i as isize - offset as isize;
                                    if idx < 0 || idx >= set.workspaces.len() as isize {
                                        None
                                    } else {
                                        Some(idx)
                                    }
                                })
                                .collect::<Vec<_>>(),
                        );
                    }
                }

                for (j, pair) in pairs.iter().enumerate() {
                    for (i, x) in pair.iter().enumerate() {
                        // Fill up sets, where necessary
                        if x.is_none() {
                            // create missing workspace
                            let (output, set) = self.sets.get_index_mut(i).unwrap();
                            set.workspaces.insert(
                                j,
                                create_workspace(
                                    workspace_state,
                                    output,
                                    &set.group,
                                    false,
                                    config.cosmic_conf.autotile,
                                    self.theme.clone(),
                                    self.appearance,
                                ),
                            );
                        }
                        // Otherwise we are fine
                    }
                }
            }
            _ => {}
        };

        self.refresh(workspace_state, xdg_activation_state)
    }

    pub fn recalculate(&mut self) {
        for set in self.sets.values_mut() {
            set.sticky_layer.recalculate();
            set.workspaces.iter_mut().for_each(|w| w.recalculate());
        }
    }

    pub fn refresh(
        &mut self,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        xdg_activation_state: &XdgActivationState,
    ) {
        match self.mode {
            WorkspaceMode::Global => {
                let Some(max) = self.sets.values().map(|set| set.workspaces.len()).max() else {
                    return;
                };

                for set in self
                    .sets
                    .values_mut()
                    .filter(|set| set.workspaces.len() < max)
                {
                    while set.workspaces.len() < max {
                        set.add_empty_workspace(workspace_state)
                    }
                }

                // add empty at the end, if necessary
                if self
                    .sets
                    .values()
                    .flat_map(|set| set.workspaces.last())
                    .any(|w| !w.is_empty() || w.pinned)
                {
                    for set in self.sets.values_mut() {
                        set.add_empty_workspace(workspace_state);
                    }
                }

                // remove empty workspaces in between, if they are not active
                let len = self.sets[0].workspaces.len();
                let mut active = self.sets[0].active;
                let mut keep = vec![true; len];
                // false-positive: we iterate over multiple sets
                #[allow(clippy::needless_range_loop)]
                for i in 0..len {
                    let has_windows = self
                        .sets
                        .values()
                        .any(|s| !s.workspaces[i].can_auto_remove(xdg_activation_state));

                    if !has_windows && i != active && i != len - 1 {
                        for workspace in self.sets.values().map(|s| &s.workspaces[i]) {
                            workspace_state.remove_workspace(workspace.handle);
                        }
                        keep[i] = false;
                    }
                }

                self.sets.values_mut().for_each(|s| {
                    let mut iter = keep.iter();
                    s.workspaces.retain(|_| *iter.next().unwrap());
                });
                active -= keep.iter().take(active + 1).filter(|keep| !**keep).count();
                self.sets.values_mut().for_each(|s| {
                    s.active = active;
                });

                if keep.iter().any(|val| !(*val)) {
                    for set in self.sets.values_mut() {
                        set.update_workspace_idxs(workspace_state);
                    }
                }
            }
            WorkspaceMode::OutputBound => {
                for set in self.sets.values_mut() {
                    set.ensure_last_empty(workspace_state, xdg_activation_state);
                }
            }
        }

        for set in self.sets.values_mut() {
            set.refresh()
        }
    }

    pub fn get(&self, num: usize, output: &Output) -> Option<&Workspace> {
        self.sets
            .get(output)
            .and_then(|set| set.workspaces.get(num))
    }

    pub fn get_mut(&mut self, num: usize, output: &Output) -> Option<&mut Workspace> {
        self.sets
            .get_mut(output)
            .and_then(|set| set.workspaces.get_mut(num))
    }

    pub fn active(
        &self,
        output: &Output,
    ) -> Option<(Option<(&Workspace, WorkspaceDelta)>, &Workspace)> {
        self.sets
            .get(output)
            .or(self.backup_set.as_ref())
            .map(|set| {
                (
                    set.previously_active.and_then(|(idx, start)| {
                        set.workspaces.get(idx).map(|previous| (previous, start))
                    }),
                    &set.workspaces[set.active],
                )
            })
    }

    pub fn active_mut(&mut self, output: &Output) -> Option<&mut Workspace> {
        self.sets
            .get_mut(output)
            .or(self.backup_set.as_mut())
            .map(|set| &mut set.workspaces[set.active])
    }

    pub fn active_num(&self, output: &Output) -> (Option<usize>, usize) {
        let set = self.sets.get(output).or(self.backup_set.as_ref()).unwrap();
        (set.previously_active.map(|(idx, _)| idx), set.active)
    }

    pub fn idx_for_handle(&self, output: &Output, handle: &WorkspaceHandle) -> Option<usize> {
        let set = self.sets.get(output).unwrap();
        set.workspaces
            .iter()
            .enumerate()
            .find_map(|(i, w)| (&w.handle == handle).then_some(i))
    }

    pub fn len(&self, output: &Output) -> usize {
        let set = self.sets.get(output).unwrap();
        set.workspaces.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Output, &WorkspaceSet)> {
        self.sets.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&Output, &mut WorkspaceSet)> {
        self.sets.iter_mut()
    }

    pub fn spaces(&self) -> impl Iterator<Item = &Workspace> {
        self.sets.values().flat_map(|set| set.workspaces.iter())
    }

    pub fn space_for_handle(&self, handle: &WorkspaceHandle) -> Option<&Workspace> {
        self.spaces().find(|w| &w.handle == handle)
    }

    pub fn space_for_handle_mut(&mut self, handle: &WorkspaceHandle) -> Option<&mut Workspace> {
        self.spaces_mut().find(|w| &w.handle == handle)
    }

    pub fn spaces_for_output(&self, output: &Output) -> impl Iterator<Item = &Workspace> {
        self.sets
            .get(output)
            .into_iter()
            .flat_map(|set| set.workspaces.iter())
    }

    pub fn spaces_mut(&mut self) -> impl Iterator<Item = &mut Workspace> {
        Box::new(
            self.sets
                .values_mut()
                .flat_map(|set| set.workspaces.iter_mut()),
        )
    }

    pub fn set_theme(&mut self, theme: cosmic::Theme) {
        for (_, s) in &mut self.sets {
            s.theme = theme.clone();

            s.sticky_layer.theme = theme.clone();
            // WMDE: minimized windows too, here and below: nothing gives them the theme later, and
            // they came back with the title bar of the previous one.
            s.sticky_layer
                .mapped()
                .chain(s.minimized_windows.iter().flat_map(|m| m.mapped()))
                .for_each(|m| {
                    m.update_theme(theme.clone());
                });

            for w in &mut s.workspaces {
                w.tiling_layer.theme = theme.clone();
                w.floating_layer.theme = theme.clone();

                w.mapped()
                    .chain(w.minimized_windows.iter().flat_map(|m| m.mapped()))
                    .for_each(|m| {
                        m.update_theme(theme.clone());
                    });
            }
        }

        self.force_redraw();
    }

    pub fn force_redraw(&mut self) {
        for (_, s) in &mut self.sets {
            s.sticky_layer.mapped().for_each(|m| {
                m.force_redraw();
            });
            s.sticky_layer.refresh();

            for w in &mut s.workspaces {
                w.mapped().for_each(|m| {
                    m.force_redraw();
                });

                w.refresh();
                w.dirty.store(true, Ordering::Relaxed);
                w.recalculate();
            }
        }
    }

    pub fn update_autotile_behavior<'a>(
        &mut self,
        behavior: TileBehavior,
        guard: &mut WorkspaceUpdateGuard<'_, State>,
        seats: impl Iterator<Item = &'a Seat<State>>,
    ) {
        self.autotile_behavior = behavior;
        self.apply_tile_change(guard, seats);
    }

    fn apply_tile_change<'a>(
        &mut self,
        guard: &mut WorkspaceUpdateGuard<'_, State>,
        seats: impl Iterator<Item = &'a Seat<State>>,
    ) {
        let seats = seats.cloned().collect::<Vec<_>>();
        for (_, set) in &mut self.sets {
            set.tiling_enabled = self.autotile;

            if matches!(self.autotile_behavior, TileBehavior::Global) {
                // must apply change to all workspaces now
                for w in &mut set.workspaces {
                    if w.tiling_enabled == self.autotile {
                        continue;
                    }
                    for s in &seats {
                        w.toggle_tiling(s, guard);
                    }
                }
            }
        }
    }

    pub fn update_autotile<'a>(
        &mut self,
        autotile: bool,
        guard: &mut WorkspaceUpdateGuard<'_, State>,
        seats: impl Iterator<Item = &'a Seat<State>>,
    ) {
        self.autotile = autotile;
        self.apply_tile_change(guard, seats);
    }

    pub fn persist(&self, config: &Config) {
        let pinned_workspaces: Vec<PinnedWorkspace> = self
            .sets
            .values()
            .flat_map(|set| &set.workspaces)
            .flat_map(|w| w.to_pinned())
            .collect();
        let config = config.cosmic_helper.clone();
        thread::spawn(move || {
            if let Err(err) = config.set("pinned_workspaces", pinned_workspaces) {
                error!(?err, "Failed to update pinned_workspaces key");
            }
        });
    }
}

#[derive(Debug)]
pub struct InvalidWorkspaceIndex;

utils::id_gen!(next_output_id, OUTPUT_ID, OUTPUT_IDS);
pub struct OutputId(usize);

impl OutputId {
    pub fn namespace_for_workspace(&self, idx: usize) -> usize {
        self.0 | (idx << (usize::BITS / 2))
    }
}

impl Drop for OutputId {
    fn drop(&mut self) {
        OUTPUT_IDS.lock().unwrap().remove(&self.0);
    }
}

impl Common {
    pub fn add_output(&mut self, output: &Output) {
        let mut shell = self.shell.write();
        shell
            .workspaces
            .add_output(output, &mut self.workspace_state.update());

        output
            .user_data()
            .insert_if_missing_threadsafe(|| OutputId(next_output_id()));

        shell.add_output_zoom_state(output, &self.event_loop_handle);

        std::mem::drop(shell);
        self.refresh(); // fixes indicies of any moved workspaces
    }

    pub fn remove_output(&mut self, output: &Output) {
        let mut shell = self.shell.write();
        let shell_ref = &mut *shell;
        // WMDE: a switcher open on the output that goes away goes with it.
        if let Some(generation) = shell_ref.switcher_generation_on(output) {
            self.event_loop_handle
                .insert_idle(move |state| state.switcher_cancel(Some(generation)));
        }
        shell_ref.remove_output(
            output,
            &mut self.workspace_state.update(),
            &self.xdg_activation_state,
            &self.event_loop_handle,
        );

        std::mem::drop(shell);
        self.refresh(); // cleans up excess of workspaces and empty workspaces
    }

    pub fn update_config(&mut self) {
        let mut shell = self.shell.write();
        let shell_ref = &mut *shell;
        shell_ref.active_hint = self.config.cosmic_conf.active_hint;
        shell_ref.appearance_conf = self.config.cosmic_conf.appearance_settings;
        if let Some(zoom_state) = shell_ref.zoom_state.as_mut() {
            zoom_state.increment = self.config.cosmic_conf.accessibility_zoom.increment;
            zoom_state.movement = self.config.cosmic_conf.accessibility_zoom.view_moves;
            zoom_state.show_overlay = self.config.cosmic_conf.accessibility_zoom.show_overlay;

            for output in shell_ref.workspaces.sets.keys() {
                let output_state = output.user_data().get::<Mutex<OutputZoomState>>().unwrap();
                let mut output_state_ref = output_state.lock().unwrap();
                let level = output_state_ref.level;
                output_state_ref.update(level, false, zoom_state.movement, zoom_state.increment);
            }
        }

        let mut workspace_state = self.workspace_state.update();
        shell_ref.workspaces.update_config(
            &self.config,
            &mut workspace_state,
            &self.xdg_activation_state,
        );

        for mapped in shell_ref.mapped() {
            mapped.update_appearance_conf(&self.config.cosmic_conf.appearance_settings);
        }
    }

    #[profiling::function]
    pub fn refresh(&mut self) {
        self.xdg_activation_state
            .retain_tokens(|_, data| data.timestamp.elapsed() < ACTIVATION_TOKEN_EXPIRE_TIME);
        self.shell.write().refresh(
            &self.xdg_activation_state,
            &mut self.workspace_state.update(),
        );
        // WMDE: a window listed in the open switcher went away: rebuild its grid.
        if self.shell.read().switcher_needs_prune() {
            self.event_loop_handle
                .insert_idle(|state| state.switcher_prune());
        }
        // WMDE: a window named on a switcher cell changed its title: rename the cell here, on the
        // main thread, never from the render.
        if self.shell.read().switcher_titles_stale() {
            self.event_loop_handle
                .insert_idle(|state| state.switcher_sync_titles());
        }
        self.popups.cleanup();
        self.toplevel_info_state.refresh(&self.workspace_state);
        self.refresh_idle_inhibit();
        if let Some(mut a11y_keyboard_monitor) = self.dbus_state.a11y_keyboard_monitor() {
            a11y_keyboard_monitor.refresh();
        }
        if let Some(windows) = self.dbus_state.windows() {
            windows.refresh(&self.display_handle, &self.toplevel_info_state);
        }
        self.image_copy_capture_state.cleanup();
        self.cleanup_cursor_images();
    }

    /// Release the enlarged cursor frames a finished shake or zoom left behind.
    fn cleanup_cursor_images(&mut self) {
        let shell = self.shell.read();
        let zoomed = shell.zoom_state.as_ref().is_some_and(|zoom_state| {
            shell
                .outputs()
                .any(|output| zoom_state.animating_level(output) > 1.0)
        });
        let now = Instant::now();
        for seat in shell.seats.iter() {
            if let Some(cursor_state) = seat
                .user_data()
                .get::<crate::backend::render::cursor::CursorState>()
            {
                cursor_state
                    .lock()
                    .unwrap()
                    .drop_magnified_frames(now, zoomed);
            }
        }
    }

    pub fn refresh_idle_inhibit(&mut self) {
        self.idle_inhibiting_surfaces.retain(|s| s.alive());

        let is_inhibited = self.idle_inhibiting_surfaces.iter().any(|surface| {
            with_states(surface, |states| {
                surface_primary_scanout_output(surface, states).is_some()
            })
        });
        self.idle_notifier_state.set_is_inhibited(is_inhibited);
    }

    #[profiling::function]
    pub fn on_commit(&mut self, surface: &WlSurface) {
        {
            let shell = self.shell.read();

            for seat in shell.seats.iter() {
                if let Some(move_grab) = seat.user_data().get::<SeatMoveGrabState>()
                    && let Some(grab_state) = move_grab.lock().unwrap().as_ref()
                {
                    let mapped = grab_state.element();
                    if mapped.active_window().wl_surface().as_deref() == Some(surface) {
                        mapped.on_commit(surface);
                    }
                }

                data_device::on_commit(surface, seat);
            }

            let is_cursor_image = shell.seats.iter().any(|seat| {
                    matches!(seat.cursor_image_status(), CursorImageStatus::Surface(ref cursor_surface) if cursor_surface == surface)
            });

            if is_cursor_image {
                with_states(surface, |states| {
                    let cursor_image_attributes = states.data_map.get::<CursorImageSurfaceData>();

                    if let Some(mut cursor_image_attributes) =
                        cursor_image_attributes.map(|attrs| attrs.lock().unwrap())
                    {
                        let buffer_delta = states
                            .cached_state
                            .get::<SurfaceAttributes>()
                            .current()
                            .buffer_delta
                            .take();
                        if let Some(buffer_delta) = buffer_delta {
                            cursor_image_attributes.hotspot -= buffer_delta;
                        }
                    }
                });
            }

            if let Some(mapped) = shell.element_for_surface(surface) {
                mapped.on_commit(surface);
            }
            if let Some(fs) = shell
                .workspaces
                .spaces()
                .flat_map(|w| w.get_fullscreen_surfaces())
                .find(|f| f.surface == *surface)
            {
                fs.surface.on_commit()
            };
        }
        self.popups.commit(surface);
    }
}

impl Shell {
    pub fn new(config: &Config) -> Self {
        let theme = cosmic::theme::system_preference();

        let tiling_exceptions = layout::TilingExceptions::new(config.tiling_exceptions.iter());

        Shell {
            workspaces: Workspaces::new(config, theme.clone()),
            seats: Seats::new(),

            pending_windows: Vec::new(),
            pending_layers: Vec::new(),
            pending_activations: HashMap::new(),
            override_redirect_windows: Vec::new(),
            session_lock: None,
            previous_workspace_idx: None,
            alt_tab: None,
            switcher: None,
            switcher_closing: None,
            xwayland_keyboard_grab: None,

            theme,
            active_hint: config.cosmic_conf.active_hint,
            panel_shadows: HashMap::new(),
            overview_mode: OverviewMode::None,
            swap_indicator: None,
            resize_mode: ResizeMode::None,
            resize_state: None,
            resize_indicator: None,
            appearance_conf: config.cosmic_conf.appearance_settings,
            zoom_state: None,
            tiling_exceptions,
            pending_focus_overrides: Vec::new(),

            #[cfg(feature = "debug")]
            debug_active: false,
        }
    }

    pub fn activate(
        &mut self,
        output: &Output,
        idx: usize,
        workspace_delta: WorkspaceDelta,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Result<Point<i32, Global>, InvalidWorkspaceIndex> {
        match &mut self.workspaces.mode {
            WorkspaceMode::OutputBound => {
                if let Some(set) = self.workspaces.sets.get_mut(output) {
                    if matches!(
                        self.overview_mode.active_trigger(),
                        Some(Trigger::Pointer(_) | Trigger::Touch(_) | Trigger::Tool(_, _))
                    ) {
                        set.workspaces[set.active].tiling_layer.cleanup_drag();
                    }
                    set.activate(idx, workspace_delta, workspace_state)?;

                    let output_geo = output.geometry();
                    Ok(
                        output_geo.loc
                            + Point::from((output_geo.size.w / 2, output_geo.size.h / 2)),
                    )
                } else {
                    Err(InvalidWorkspaceIndex)
                }
            }
            WorkspaceMode::Global => {
                for set in self.workspaces.sets.values_mut() {
                    set.activate(idx, workspace_delta, workspace_state)?;
                }
                let output_geo = output.geometry();
                Ok(output_geo.loc + Point::from((output_geo.size.w / 2, output_geo.size.h / 2)))
            }
        }
    }

    pub fn update_workspace_delta(&mut self, output: &Output, delta: f64, forward: bool) {
        match &mut self.workspaces.mode {
            WorkspaceMode::OutputBound => {
                if let Some(set) = self.workspaces.sets.get_mut(output) {
                    set.update_workspace_delta(delta, forward);
                }
            }
            WorkspaceMode::Global => {
                for set in self.workspaces.sets.values_mut() {
                    set.update_workspace_delta(delta, forward);
                }
            }
        }
    }

    pub fn end_workspace_swipe(
        &mut self,
        output: &Output,
        velocity: f64,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Result<Point<i32, Global>, InvalidWorkspaceIndex> {
        match &mut self.workspaces.mode {
            WorkspaceMode::OutputBound => {
                if let Some(set) = self.workspaces.sets.get_mut(output) {
                    if matches!(
                        self.overview_mode.active_trigger(),
                        Some(Trigger::Pointer(_) | Trigger::Touch(_) | Trigger::Tool(_, _))
                    ) {
                        set.workspaces[set.active].tiling_layer.cleanup_drag();
                    }
                    if let Some((
                        _,
                        WorkspaceDelta::Gesture {
                            percentage: delta,
                            forward,
                        },
                    )) = set.previously_active
                    {
                        if (velocity > 0.0 && velocity.abs() >= GESTURE_VELOCITY_THRESHOLD)
                            || (velocity.abs() < GESTURE_VELOCITY_THRESHOLD
                                && delta.abs() > GESTURE_POSITION_THRESHOLD)
                        {
                            set.activate(
                                set.active,
                                WorkspaceDelta::new_gesture_end(
                                    delta.abs(),
                                    velocity.abs(),
                                    forward,
                                ),
                                workspace_state,
                            )?;
                        } else {
                            set.activate_previous(
                                WorkspaceDelta::new_gesture_end(
                                    1.0 - delta.abs(),
                                    velocity.abs(),
                                    !forward,
                                ),
                                workspace_state,
                            )?;
                        }
                    }

                    let output_geo = output.geometry();
                    Ok(
                        output_geo.loc
                            + Point::from((output_geo.size.w / 2, output_geo.size.h / 2)),
                    )
                } else {
                    Err(InvalidWorkspaceIndex)
                }
            }
            WorkspaceMode::Global => {
                for set in self.workspaces.sets.values_mut() {
                    if let Some((
                        _,
                        WorkspaceDelta::Gesture {
                            percentage: delta,
                            forward,
                        },
                    )) = set.previously_active
                    {
                        if (velocity > 0.0 && velocity.abs() >= GESTURE_VELOCITY_THRESHOLD)
                            || (velocity.abs() < GESTURE_VELOCITY_THRESHOLD
                                && delta.abs() > GESTURE_POSITION_THRESHOLD)
                        {
                            set.activate(
                                set.active,
                                WorkspaceDelta::new_gesture_end(
                                    delta.abs(),
                                    velocity.abs(),
                                    forward,
                                ),
                                workspace_state,
                            )?;
                        } else {
                            set.activate_previous(
                                WorkspaceDelta::new_gesture_end(
                                    1.0 - delta.abs(),
                                    velocity.abs(),
                                    !forward,
                                ),
                                workspace_state,
                            )?;
                        }
                    }
                }
                Err(InvalidWorkspaceIndex)
            }
        }
    }

    pub fn active_space(&self, output: &Output) -> Option<&Workspace> {
        self.workspaces.active(output).map(|(_, active)| active)
    }

    pub fn active_space_mut(&mut self, output: &Output) -> Option<&mut Workspace> {
        self.workspaces.active_mut(output)
    }

    /// get the parent output of the window which has keyboard focus (for a given seat)
    pub fn get_output_for_focus(&self, seat: &Seat<State>) -> Option<Output> {
        let mut focus_target = seat.get_keyboard().unwrap().current_focus()?;

        // WMDE: a popup counts by the root of its chain, a window or a layer surface. By its
        // parent window alone, a popup of a layer surface (the Start menu of the panel) and a
        // submenu had no output; the seat then had no focused output, and the render order
        // judged a fullscreen window focused by the focus stack and hid the Top layer, the
        // focused menu with it.
        if let KeyboardFocusTarget::Popup(popup) = &focus_target {
            let root = find_popup_root_surface(popup).ok()?;
            focus_target = match self.element_for_surface(&root) {
                Some(element) => KeyboardFocusTarget::Element(element.clone()),
                None => KeyboardFocusTarget::LayerSurface(self.outputs().find_map(|output| {
                    layer_map_for_output(output)
                        .layer_for_surface(&root, WindowSurfaceType::TOPLEVEL)
                        .cloned()
                })?),
            };
        }

        match focus_target {
            KeyboardFocusTarget::Element(elem) => {
                if seat
                    .user_data()
                    .get::<SeatMoveGrabState>()
                    .is_some_and(|state| {
                        state
                            .lock()
                            .unwrap()
                            .as_ref()
                            .is_some_and(|state| state.element() == elem)
                    })
                {
                    return Some(seat.active_output());
                }

                self.outputs()
                    .find(|output| {
                        let is_sticky = self
                            .workspaces
                            .sets
                            .get(*output)
                            .unwrap()
                            .sticky_layer
                            .mapped()
                            .any(|m| m == &elem);

                        let workspace = self.active_space(output).unwrap();
                        let is_mapped = workspace.mapped().any(|m| m == &elem);

                        is_sticky || is_mapped
                    })
                    .cloned()
            }
            KeyboardFocusTarget::Fullscreen(elem) => self
                .outputs()
                .find(|output| {
                    let workspace = self.active_space(output).unwrap();
                    workspace
                        .get_fullscreen_surfaces()
                        .any(|f| f.surface == elem)
                })
                .cloned(),
            KeyboardFocusTarget::Group(WindowGroup { node, .. }) => self
                .outputs()
                .find(|output| {
                    self.workspaces
                        .active(output)
                        .unwrap()
                        .1
                        .tiling_layer
                        .has_node(&node)
                })
                .cloned(),
            KeyboardFocusTarget::LayerSurface(layer) => self
                .outputs()
                .find(|output| layer_map_for_output(output).layers().any(|l| l == &layer))
                .cloned(),
            KeyboardFocusTarget::LockSurface(surface) => self
                .session_lock
                .as_ref()?
                .surfaces
                .iter()
                .find_map(|(output, s)| (s == &surface).then_some(output))
                .cloned(),
            KeyboardFocusTarget::Popup(_) => unreachable!(),
        }
    }

    /// Coerce a keyboard focus target into a CosmicMapped element. This is useful when performing window specific
    /// actions, such as closing a window
    pub fn focused_element(&self, focus_target: &KeyboardFocusTarget) -> Option<CosmicMapped> {
        match focus_target {
            KeyboardFocusTarget::Element(window) => Some(window).cloned(),
            KeyboardFocusTarget::Popup(PopupKind::Xdg(popup)) => {
                if let Some(parent) = popup.get_parent_surface() {
                    self.element_for_surface(&parent).cloned()
                } else {
                    None
                }
            }
            KeyboardFocusTarget::Popup(PopupKind::InputMethod(popup)) => {
                if let Some(parent) = popup.get_parent() {
                    self.element_for_surface(&parent.surface).cloned()
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Close the focused keyboard focus target
    pub fn close_focused(&self, focus_target: &KeyboardFocusTarget) {
        match focus_target {
            KeyboardFocusTarget::Group(_group) => {
                //TODO: decide if we want close actions to apply to groups
            }
            KeyboardFocusTarget::Fullscreen(surface) => {
                surface.close();
            }
            x => {
                if let Some(mapped) = self.focused_element(x) {
                    mapped.send_close();
                }
            }
        }
    }

    pub fn refresh_active_space(&mut self, output: &Output) {
        if let Some(w) = self.workspaces.active_mut(output) {
            w.refresh()
        }
    }

    pub fn visible_output_for_surface(&self, surface: &WlSurface) -> Option<&Output> {
        // NOTE: Keep in sync with surface iteration in `render_input_order_internal`

        if let Some(session_lock) = &self.session_lock {
            if let Some((output, _)) = session_lock
                .surfaces
                .iter()
                .find(|(_, v)| v.wl_surface() == surface)
            {
                return Some(output);
            }
            for o in self.outputs() {
                let map = layer_map_for_output(o);
                if let Some(layer_surface) = map.layer_for_surface(surface, WindowSurfaceType::ALL)
                {
                    if layer_show_on_lock(layer_surface.wl_surface()) {
                        return Some(o);
                    } else {
                        return None;
                    }
                }
            }
        }

        self.outputs()
            // layer map surface?
            .find(|o| {
                let map = layer_map_for_output(o);
                map.layer_for_surface(surface, WindowSurfaceType::ALL)
                    .is_some()
            })
            // pending layer map surface?
            .or_else(|| {
                self.pending_layers.iter().find_map(|pending| {
                    let mut found = false;
                    pending.surface.with_surfaces(|s, _| {
                        if s == surface {
                            found = true;
                        }
                    });
                    found.then_some(&pending.output)
                })
            })
            // override redirect window?
            .or_else(|| {
                self.outputs().find(|o| {
                    self.override_redirect_windows.iter().any(|or| {
                        if or.wl_surface().as_ref() == Some(surface) {
                            or.geometry()
                                .as_global()
                                .intersection(o.geometry())
                                .is_some()
                        } else {
                            false
                        }
                    })
                })
            })
            // sticky window ?
            .or_else(|| {
                self.outputs().find(|o| {
                    self.workspaces.sets[*o]
                        .sticky_layer
                        .mapped()
                        .any(|e| e.has_surface(surface, WindowSurfaceType::ALL))
                })
            })
            // normal window?
            .or_else(|| {
                self.outputs().find(|o| {
                    let workspace = self.active_space(o).unwrap();

                    workspace
                        .get_fullscreen_surfaces()
                        .any(|f| f.surface.has_surface(surface, WindowSurfaceType::ALL))
                        || workspace
                            .mapped()
                            .any(|e| e.has_surface(surface, WindowSurfaceType::ALL))
                })
            })
            // cursor and drag surfaces
            .or_else(|| {
                self.outputs().find(|o| {
                    self.seats
                        .iter()
                        .filter(|seat| seat.active_output() == **o)
                        .any(|seat| {
                            let cursor_status = seat.cursor_image_status();
                            if let CursorImageStatus::Surface(s) = cursor_status
                                && s == *surface
                            {
                                return true;
                            }

                            if let Some(move_grab) = seat.user_data().get::<SeatMoveGrabState>()
                                && let Some(grab_state) = move_grab.lock().unwrap().as_ref()
                            {
                                for (window, _) in grab_state.element().windows() {
                                    let mut matches = false;
                                    window.0.with_surfaces(|s, _| {
                                        matches |= s == surface;
                                    });
                                    if matches {
                                        return true;
                                    }
                                }
                            }

                            get_dnd_icon(seat).is_some_and(|icon| icon.surface == *surface)
                        })
                })
            })
    }

    pub fn workspace_for_surface(&self, surface: &WlSurface) -> Option<(WorkspaceHandle, Output)> {
        match self.outputs().find(|o| {
            let map = layer_map_for_output(o);
            map.layer_for_surface(surface, WindowSurfaceType::ALL)
                .is_some()
        }) {
            Some(output) => self
                .workspaces
                .spaces()
                .find(move |workspace| workspace.output() == output)
                .map(|w| (w.handle, output.clone())),
            None => self
                .workspaces
                .spaces()
                .find(|w| {
                    w.get_fullscreen_surfaces()
                        .any(|f| f.surface.has_surface(surface, WindowSurfaceType::ALL))
                        || w.mapped()
                            .any(|e| e.has_surface(surface, WindowSurfaceType::ALL))
                        || w.minimized_windows.iter().any(|m| {
                            m.mapped()
                                .is_some_and(|m| m.has_surface(surface, WindowSurfaceType::ALL))
                        })
                })
                .map(|w| (w.handle, w.output().clone())),
        }
    }

    pub fn element_for_surface<S>(&self, surface: &S) -> Option<&CosmicMapped>
    where
        CosmicSurface: PartialEq<S>,
    {
        self.workspaces.sets.values().find_map(|set| {
            set.minimized_windows
                .iter()
                .find(|w| w.windows().any(|s| &s == surface))
                .and_then(|w| w.mapped())
                .or_else(|| {
                    set.sticky_layer
                        .mapped()
                        .find(|w| w.windows().any(|(s, _)| &s == surface))
                })
                .or_else(|| {
                    set.workspaces
                        .iter()
                        .find_map(|w| w.element_for_surface(surface))
                })
        })
    }

    fn parent_of(&self, window: &CosmicSurface) -> Option<KeyboardFocusTarget> {
        self.mapped()
            .find(|mapped| mapped.active_window().is_parent_of(window))
            .cloned()
            .map(KeyboardFocusTarget::Element)
            .or_else(|| {
                self.workspaces
                    .spaces()
                    .flat_map(|workspace| workspace.get_fullscreen_surfaces())
                    .find(|fullscreen| fullscreen.surface.is_parent_of(window))
                    .map(|fullscreen| KeyboardFocusTarget::Fullscreen(fullscreen.surface.clone()))
            })
    }

    /// WMDE: the window `surface` belongs to: mapped, minimized or fullscreen.
    fn window_for<S>(&self, surface: &S) -> Option<CosmicSurface>
    where
        CosmicSurface: PartialEq<S>,
    {
        self.mapped()
            .map(|mapped| mapped.active_window())
            .chain(
                self.workspaces
                    .spaces()
                    .flat_map(|workspace| workspace.get_fullscreen_surfaces())
                    .map(|fullscreen| fullscreen.surface.clone()),
            )
            .find(|window| window == surface)
    }

    /// WMDE: the windows whose chain of parents leads to `window`, nearest first. They have no
    /// panel button of their own (`ToplevelInfoState::family_roots`), so they are minimized
    /// and restored with it.
    fn descendants_of(&self, window: &CosmicSurface) -> Vec<CosmicSurface> {
        let windows = self
            .mapped()
            .map(|mapped| mapped.active_window())
            .collect::<Vec<_>>();
        // X11 `WM_TRANSIENT_FOR` is not validated and can form a cycle
        let mut family = vec![window.clone()];
        let mut next = 0;
        while let Some(parent) = family.get(next).cloned() {
            for child in &windows {
                if !family.contains(child) && parent.is_parent_of(child) {
                    family.push(child.clone());
                }
            }
            next += 1;
        }
        family.remove(0);
        family
    }

    fn modal_child_for(&self, parent: &CosmicSurface) -> Option<CosmicMapped> {
        // `FloatingLayout::mapped()` iterates top-to-bottom.
        self.mapped()
            .find(|mapped| {
                let window = mapped.active_window();
                window.is_modal_dialog() && parent.is_parent_of(&window)
            })
            .cloned()
    }

    fn deepest_modal_child_for(&self, parent: &CosmicSurface) -> Option<CosmicMapped> {
        // X11 `WM_TRANSIENT_FOR` is not validated and can form a cycle
        let mut visited: SmallVec<[CosmicSurface; 4]> = smallvec![parent.clone()];
        let mut dialog = None;

        while let Some(child) = self
            .modal_child_for(visited.last().unwrap())
            .filter(|child| !visited.contains(&child.active_window()))
        {
            visited.push(child.active_window());
            dialog = Some(child);
        }

        dialog
    }

    fn block_by_modal_child<S>(&mut self, surface: &S, modal: ModalBehavior) -> bool
    where
        CosmicSurface: PartialEq<S>,
    {
        if modal == ModalBehavior::Ignore {
            return false;
        }
        let parent = self
            .element_for_surface(surface)
            .map(|mapped| mapped.active_window())
            .or_else(|| {
                self.workspaces
                    .spaces()
                    .flat_map(|workspace| workspace.get_fullscreen_surfaces())
                    .find(|fullscreen| &fullscreen.surface == surface)
                    .map(|fullscreen| fullscreen.surface.clone())
            });
        let Some(dialog) = parent.and_then(|parent| self.deepest_modal_child_for(&parent)) else {
            return false;
        };
        self.shake_modal_dialog(&dialog);
        true
    }

    fn modal_parent_to_refocus<S>(&self, surface: &S, seat: &Seat<State>) -> Option<CosmicSurface>
    where
        CosmicSurface: PartialEq<S>,
    {
        let dialog = self.element_for_surface(surface)?.active_window();
        if !dialog.is_modal_dialog() {
            return None;
        }

        let focused_on_dialog = matches!(
            seat.get_keyboard().and_then(|k| k.current_focus()),
            Some(KeyboardFocusTarget::Element(m)) if &m.active_window() == surface
        );
        if !focused_on_dialog {
            return None;
        }

        self.mapped()
            .find(|m| m.active_window().is_parent_of(&dialog))
            .map(|parent| parent.active_window())
    }

    pub fn shake_modal_dialog(&mut self, mapped: &CosmicMapped) {
        for set in self.workspaces.sets.values_mut() {
            set.sticky_layer.shake(mapped);
            for workspace in set.workspaces.iter_mut() {
                workspace.floating_layer.shake(mapped);
            }
        }
    }

    pub fn resolve_modal_redirect(&self, target: &KeyboardFocusTarget) -> Option<CosmicMapped> {
        self.deepest_modal_child_for(&target.active_window()?)
    }

    pub fn is_surface_mapped<S>(&self, surface: &S) -> bool
    where
        CosmicSurface: PartialEq<S>,
    {
        self.workspaces.sets.values().any(|set| {
            set.minimized_windows
                .iter()
                .any(|w| w.windows().any(|s| &s == surface))
                || set
                    .sticky_layer
                    .mapped()
                    .any(|m| m.windows().any(|(s, _)| &s == surface))
                || set.workspaces.iter().any(|w| {
                    w.get_fullscreen_surfaces().any(|f| &f.surface == surface)
                        || w.minimized_windows
                            .iter()
                            .any(|m| m.windows().any(|s| &s == surface))
                        || w.floating_layer
                            .mapped()
                            .any(|m| m.windows().any(|(s, _)| &s == surface))
                        || w.tiling_layer
                            .mapped()
                            .any(|(m, _)| m.windows().any(|(s, _)| &s == surface))
                })
        })
    }

    pub fn space_for(&self, mapped: &CosmicMapped) -> Option<&Workspace> {
        self.workspaces.spaces().find(|workspace| {
            workspace.mapped().any(|m| m == mapped)
                || workspace
                    .minimized_windows
                    .iter()
                    .any(|m| m.mapped() == Some(mapped))
        })
    }

    pub fn space_for_mut(&mut self, mapped: &CosmicMapped) -> Option<&mut Workspace> {
        self.workspaces.spaces_mut().find(|workspace| {
            workspace.mapped().any(|m| m == mapped)
                || workspace
                    .minimized_windows
                    .iter()
                    .any(|m| m.mapped() == Some(mapped))
        })
    }

    pub fn outputs(&self) -> impl DoubleEndedIterator<Item = &Output> {
        self.workspaces.sets.keys()
    }

    pub fn next_output(&self, current_output: &Output, direction: Direction) -> Option<&Output> {
        // WMDE: the candidate filter moved to `neighbor_outputs` so that the pointer edge remap
        // works off the very same notion of adjacency; picking the nearest one is upstream's.
        self.neighbor_outputs(current_output, direction)
            .min_by_key(|(_, res)| *res)
            .map(|(o, _)| o)
    }

    /// WMDE: the outputs adjacent to `current_output` in `direction`, each with the distance
    /// between the two origins along that axis. Upstream had this inline in `next_output` and
    /// only ever kept the nearest of them; the pointer edge remap consumes the candidates too,
    /// but ranks them by `edge_gap`, because two outputs stacked along the crossed edge share
    /// it - the origin distance is only for `next_output`.
    fn neighbor_outputs<'a>(
        &'a self,
        current_output: &Output,
        direction: Direction,
    ) -> impl Iterator<Item = (&'a Output, i32)> + use<'a> {
        let current_output_geo = current_output.geometry();
        let current_output = current_output.clone();
        self.outputs()
            .filter(move |o| **o != current_output)
            .filter(move |o| {
                let geo = o.geometry();
                match direction {
                    Direction::Left | Direction::Right => {
                        geo.loc.y < current_output_geo.loc.y + current_output_geo.size.h
                            && geo.loc.y + geo.size.h > current_output_geo.loc.y
                    }
                    Direction::Up | Direction::Down => {
                        geo.loc.x < current_output_geo.loc.x + current_output_geo.size.w
                            && geo.loc.x + geo.size.w > current_output_geo.loc.x
                    }
                }
            })
            .filter_map(move |o| {
                let origin = o.geometry().loc;
                let res = match direction {
                    Direction::Up => current_output_geo.loc.y - origin.y,
                    Direction::Down => origin.y - current_output_geo.loc.y,
                    Direction::Left => current_output_geo.loc.x - origin.x,
                    Direction::Right => origin.x - current_output_geo.loc.x,
                };
                if res > 0 { Some((o, res)) } else { None }
            })
    }

    /// WMDE: pick the output a relative pointer motion lands on, and where on it.
    ///
    /// Upstream chose the output containing the raw position and clamped the position into it.
    /// Neighbours of different LOGICAL size along a shared edge break that twice over: only the
    /// part of the taller output that overlaps the shorter one in global coordinates can be
    /// reached, and coming back out of the rest of it the raw position is inside no output at all,
    /// so the current output is kept and the clamp pins the pointer to its edge - an invisible
    /// wall.
    ///
    /// Crossing an edge now remaps the coordinate along it: the fraction of the current output's
    /// edge the pointer left at becomes the same fraction of the neighbouring edge, over the full
    /// edges, not over the overlapping part (over the overlap the live 1920x1080 next to
    /// 2560x1600 pair maps onto itself and nothing is fixed). The coordinate perpendicular to the
    /// edge keeps its raw value, so the overshoot carries into the neighbour. Adjacency is
    /// `neighbor_outputs`, the same notion the keyboard output shortcuts use through
    /// `next_output`.
    ///
    /// The edge is mapped onto the whole nearest wall - every adjacent output whose facing edge
    /// sits at the smallest `edge_gap`, not just the nearest single one `next_output` answers
    /// with. Two outputs stacked along the crossed edge cover it together, and mapping onto
    /// their combined span keeps an arrangement that already lined up mapping onto itself,
    /// exactly as upstream had it; taking one of the two instead would fold the whole edge onto
    /// it and leave the other unreachable, in an order that depends on which one was plugged in
    /// first.
    ///
    /// A wall whose gap is not zero is crossable: the remap carries the pointer over the dead
    /// band that upstream walled off. Deliberate - the keyboard's `next_output` already crosses
    /// such a gap, and layouts with one only come from a hand-edited or stale display config.
    ///
    /// With no neighbour that way, with the pointer not on `current_output` to begin with, with
    /// `confined`, or with `remap` false, this is upstream's lookup followed by upstream's clamp
    /// and nothing else.
    ///
    /// The output is still the one the resulting position is inside of, so a delta long enough to
    /// clear the whole wall in one event lands past it, as upstream had it; the nearest neighbour
    /// takes the position only when no output holds it - a gap between the outputs of the wall.
    ///
    /// `confined` must be the seat's `pointer_confined`: the confine fallback in `input::mod`
    /// retries `(original.x, position.y)` and `(position.x, original.y)`, a decomposition that
    /// only means anything while `position` is `original_position` plus the raw delta.
    ///
    /// `remap` is the caller's policy switch: the `pointer_edge_remap` setting, and while a
    /// window move grab is active also `pointer_edge_remap_while_dragging`. It is a separate
    /// parameter from `confined` because `confined` carries the invariant above, which `remap`
    /// does not.
    pub fn resolve_pointer_motion(
        &self,
        current_output: &Output,
        original_position: Point<f64, Global>,
        mut position: Point<f64, Global>,
        confined: bool,
        remap: bool,
    ) -> (Output, Point<f64, Global>) {
        let current_rect = pointer_rect(current_output);

        // `contains` also keeps a stale `seat.active_output()` from reading as an edge crossing;
        // in the normal flow the previous event's clamp guarantees it
        let remapped = if confined || !remap || !current_rect.contains(original_position) {
            None
        } else {
            edge_crossings(current_rect, original_position, position)
                .into_iter()
                .flatten()
                // the crossing test above uses `pointer_rect`, the output lookup below uses
                // `geometry()`, and `geometry()` may round the logical span up past it; inside
                // that sub-pixel band the lookup would keep the current output while the
                // crossing test fires, and the along-edge coordinate would be remapped again
                // on every event without ever crossing. The lookup's verdict wins. Lazy: the
                // filter only runs when a crossing was detected.
                .filter(|_| !current_output.geometry().to_f64().contains(position))
                .find_map(|(direction, t)| {
                    let current_geo = current_output.geometry();
                    let nearest = self
                        .neighbor_outputs(current_output, direction)
                        .map(|(o, _)| edge_gap(current_geo, o.geometry(), direction))
                        .min()?;
                    let wall = wall_span(
                        self.neighbor_outputs(current_output, direction)
                            .filter(|(o, _)| {
                                edge_gap(current_geo, o.geometry(), direction) == nearest
                            })
                            .map(|(o, _)| pointer_rect(o)),
                        direction,
                    )?;
                    let remapped = remap_along_edge(
                        current_rect,
                        wall,
                        direction,
                        t,
                        original_position,
                        position,
                    )?;
                    Some((direction, remapped))
                })
        };

        let crossed = remapped.map(|(direction, remapped_position)| {
            position = remapped_position;
            direction
        });

        let output = match (
            self.outputs()
                .find(|output| output.geometry().to_f64().contains(position)),
            crossed,
        ) {
            (Some(output), _) => output.clone(),
            // the outputs of a wall need not touch: a remapped position may land in a gap between
            // two of them, and then the nearest one in the crossed direction takes it
            (None, Some(direction)) => self
                .next_output(current_output, direction)
                .unwrap_or(current_output)
                .clone(),
            (None, None) => current_output.clone(),
        };

        // the clamp is upstream's, see `pointer_rect`; it has to run after the remap, because a
        // fraction of exactly 1.0 lands one ulp outside the half-open span and the unscaled
        // residual can push past either end of the neighbour. The span from the top of the
        // function is reused when the pointer stayed on the same output - the common case -
        // because `pointer_rect` reads mode, transform and scale on every call.
        let rect = if output == *current_output {
            current_rect
        } else {
            pointer_rect(&output)
        };
        position.x = position
            .x
            .clamp(rect.loc.x, (rect.loc.x + rect.size.w).next_down());
        position.y = position
            .y
            .clamp(rect.loc.y, (rect.loc.y + rect.size.h).next_down());
        (output, position)
    }

    pub fn builtin_output(&self) -> Option<&Output> {
        self.outputs().find(|output| output.is_internal())
    }

    pub fn global_space(&self) -> Rectangle<i32, Global> {
        self.outputs()
            .fold(
                Option::<Rectangle<i32, Global>>::None,
                |maybe_geo, output| match maybe_geo {
                    Some(rect) => Some(rect.merge(output.geometry())),
                    None => Some(output.geometry()),
                },
            )
            .unwrap_or_else(Rectangle::default)
    }

    pub fn animations_going(&self) -> bool {
        self.workspaces.sets.values().any(|set| {
            set.previously_active
                .as_ref()
                .is_some_and(|(_, delta)| delta.is_animating())
                || set.sticky_layer.animations_going()
        }) || !matches!(
            self.overview_mode,
            OverviewMode::None | OverviewMode::Active(_)
        ) || !matches!(
            self.resize_mode,
            ResizeMode::None | ResizeMode::Active(_, _)
        ) || self
            .workspaces
            .spaces()
            .any(|workspace| workspace.animations_going())
            || self.zoom_state.as_ref().is_some_and(|_| {
                self.outputs().any(|o| {
                    o.user_data()
                        .get::<Mutex<OutputZoomState>>()
                        .is_some_and(|state| state.lock().unwrap().is_animating())
                })
            })
            || self.seats.iter().any(|seat| {
                seat.user_data()
                    .get::<crate::backend::render::cursor::CursorState>()
                    .is_some_and(|state| state.lock().unwrap().is_magnifying())
            })
            // WMDE: the window switcher opening and closing.
            || self.switcher_animating()
            // WMDE: the restore of a window dragged out of a snap runs with the pointer still.
            || self.seats.iter().any(|seat| {
                seat.user_data()
                    .get::<SeatMoveGrabState>()
                    .is_some_and(|state| {
                        state
                            .lock()
                            .unwrap()
                            .as_ref()
                            .is_some_and(|grab| grab.is_animating())
                    })
            })
    }

    pub fn update_animations(&mut self) -> HashMap<ClientId, Client> {
        let mut clients = HashMap::new();
        for set in self.workspaces.sets.values_mut() {
            set.sticky_layer.update_animation_state();
        }
        for workspace in self.workspaces.spaces_mut() {
            clients.extend(workspace.update_animations());
        }
        clients
    }

    pub fn set_overview_mode(
        &mut self,
        enabled: Option<Trigger>,
        evlh: LoopHandle<'static, crate::state::State>,
    ) {
        if let Some(trigger) = enabled {
            if !matches!(
                self.overview_mode,
                OverviewMode::Started(_, _) | OverviewMode::Active(_)
            ) {
                if matches!(trigger, Trigger::KeyboardSwap(_, _)) {
                    self.swap_indicator = Some(SwapIndicator::new(evlh, self.theme.clone()));
                }
                self.overview_mode = OverviewMode::Started(trigger, Instant::now());
            }
        } else if matches!(
            self.overview_mode,
            OverviewMode::Started(_, _) | OverviewMode::Active(_)
        ) {
            let (reverse_duration, trigger) =
                if let OverviewMode::Started(trigger, start) = self.overview_mode.clone() {
                    (
                        ANIMATION_DURATION
                            - Instant::now().duration_since(start).min(ANIMATION_DURATION),
                        Some(trigger),
                    )
                } else {
                    (Duration::ZERO, self.overview_mode.active_trigger().cloned())
                };
            self.overview_mode = OverviewMode::Ended(trigger, Instant::now() - reverse_duration);
        }
    }

    pub fn overview_mode(&self) -> (OverviewMode, Option<SwapIndicator>) {
        if let OverviewMode::Started(trigger, timestamp) = &self.overview_mode
            && Instant::now().duration_since(*timestamp) > ANIMATION_DURATION
        {
            return (
                OverviewMode::Active(trigger.clone()),
                self.swap_indicator.clone(),
            );
        }
        if let OverviewMode::Ended(_, timestamp) = &self.overview_mode
            && Instant::now().duration_since(*timestamp) > ANIMATION_DURATION
        {
            return (OverviewMode::None, None);
        }

        (self.overview_mode.clone(), self.swap_indicator.clone())
    }

    pub fn set_resize_mode(
        &mut self,
        enabled: Option<(shortcuts::Binding, ResizeDirection)>,
        config: &Config,
        evlh: LoopHandle<'static, crate::state::State>,
    ) {
        if let Some((pattern, direction)) = enabled {
            if let ResizeMode::Started(old_pattern, _, old_direction) = &mut self.resize_mode {
                *old_pattern = pattern;
                *old_direction = direction;
            } else {
                self.resize_mode = ResizeMode::Started(pattern, Instant::now(), direction);
            }
            self.resize_indicator = Some(ResizeIndicator::new(
                direction,
                config,
                evlh,
                self.theme.clone(),
            ));
        } else if let Some(direction) = self.resize_mode.active_direction() {
            self.resize_mode = ResizeMode::Ended(Instant::now(), direction);
            if let Some((_, direction, edge, _, _, _)) = self.resize_state.as_ref() {
                self.finish_resize(*direction, *edge);
            }
        }
    }

    pub fn resize_mode(&self) -> (ResizeMode, Option<ResizeIndicator>) {
        if let ResizeMode::Started(binding, timestamp, direction) = &self.resize_mode
            && Instant::now().duration_since(*timestamp) > ANIMATION_DURATION
        {
            return (
                ResizeMode::Active(binding.clone(), *direction),
                self.resize_indicator.clone(),
            );
        }
        if let ResizeMode::Ended(timestamp, _) = self.resize_mode
            && Instant::now().duration_since(timestamp) > ANIMATION_DURATION
        {
            return (ResizeMode::None, None);
        }

        (self.resize_mode.clone(), self.resize_indicator.clone())
    }

    pub fn stacking_indicator(
        &self,
        output: &Output,
        layer: ManagedLayer,
    ) -> Option<Rectangle<i32, Local>> {
        match layer {
            ManagedLayer::Sticky => self
                .workspaces
                .sets
                .get(output)
                .and_then(|set| set.sticky_layer.stacking_indicator()),
            ManagedLayer::Floating => self
                .active_space(output)?
                .floating_layer
                .stacking_indicator(),
            ManagedLayer::Tiling => self.active_space(output)?.tiling_layer.stacking_indicator(),
            ManagedLayer::Fullscreen => None,
        }
    }

    pub fn appearance_config(&self) -> AppearanceConfig {
        self.appearance_conf
    }

    pub fn add_output_zoom_state(&self, output: &Output, loop_handle: &LoopHandle<'static, State>) {
        if let Some(state) = self.zoom_state.as_ref() {
            output.user_data().insert_if_missing_threadsafe(|| {
                Mutex::new(OutputZoomState::new(
                    &state.seat,
                    output,
                    1.0,
                    state.increment,
                    state.movement,
                    loop_handle.clone(),
                    self.theme.clone(),
                ))
            });
        }
    }

    pub fn trigger_zoom(
        &mut self,
        seat: &Seat<State>,
        output: Option<&Output>,
        level: f64,
        zoom_config: &ZoomConfig,
        animate: bool,
        loop_handle: &LoopHandle<'static, State>,
    ) {
        if self.zoom_state.is_none() && level == 1. {
            return;
        }

        let outputs = output.map(|o| vec![o]).unwrap_or(self.outputs().collect());
        if self.zoom_state.is_none() {
            for output in self.outputs() {
                output.user_data().insert_if_missing_threadsafe(|| {
                    Mutex::new(OutputZoomState::new(
                        seat,
                        output,
                        1.0,
                        zoom_config.increment,
                        zoom_config.view_moves,
                        loop_handle.clone(),
                        self.theme.clone(),
                    ))
                });
            }
        }

        let mut toggled = self.zoom_state.is_none();
        if let Some(old_state) = self.zoom_state.as_ref()
            && &old_state.seat != seat
        {
            return;
        }

        for output in &outputs {
            let output_state = output.user_data().get::<Mutex<OutputZoomState>>().unwrap();
            output_state.lock().unwrap().update(
                level,
                animate,
                zoom_config.view_moves,
                zoom_config.increment,
            );
        }

        let all_outputs_off = self.outputs().all(|o| {
            o.user_data()
                .get::<Mutex<OutputZoomState>>()
                .unwrap()
                .lock()
                .unwrap()
                .current_level()
                == 1.0
        });
        toggled = toggled || all_outputs_off;

        if toggled {
            let value = !all_outputs_off;
            let _ = loop_handle.insert_idle(move |state| {
                state.common.a11y_state.set_screen_magnifier(value);
            });
        }

        self.zoom_state = Some(ZoomState {
            seat: seat.clone(),
            show_overlay: zoom_config.show_overlay,
            increment: zoom_config.increment,
            movement: zoom_config.view_moves,
        });

        self.update_focal_point(
            seat,
            seat.get_pointer().unwrap().current_location().as_global(),
            zoom_config.view_moves,
        );
    }

    pub fn update_focal_point(
        &mut self,
        seat: &Seat<State>,
        original_position: Point<f64, Global>,
        movement: ZoomMovement,
    ) {
        if let Some(state) = self.zoom_state.as_mut() {
            if &state.seat != seat {
                return;
            }

            let cursor_position = seat.get_pointer().unwrap().current_location().as_global();

            state.update_focal_point(
                &seat.active_output(),
                cursor_position,
                original_position,
                movement,
            );
        }
    }

    pub fn zoom_state(&self) -> Option<&ZoomState> {
        self.zoom_state.as_ref()
    }

    fn refresh(
        &mut self,
        xdg_activation_state: &XdgActivationState,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) {
        match &self.overview_mode {
            OverviewMode::Started(trigger, timestamp)
                if Instant::now().duration_since(*timestamp) > ANIMATION_DURATION =>
            {
                self.overview_mode = OverviewMode::Active(trigger.clone());
            }
            OverviewMode::Ended(_, timestamp)
                if Instant::now().duration_since(*timestamp) > ANIMATION_DURATION =>
            {
                self.overview_mode = OverviewMode::None;
                self.swap_indicator = None;
            }
            _ => {}
        }

        match &self.resize_mode {
            ResizeMode::Started(binding, timestamp, direction)
                if Instant::now().duration_since(*timestamp) > ANIMATION_DURATION =>
            {
                self.resize_mode = ResizeMode::Active(binding.clone(), *direction);
            }
            ResizeMode::Ended(timestamp, _)
                if Instant::now().duration_since(*timestamp) > ANIMATION_DURATION =>
            {
                self.resize_mode = ResizeMode::None;
                self.resize_indicator = None;
            }
            _ => {}
        }

        if self.zoom_state.is_some() {
            let mut all_outputs_off = true;
            for output in self.outputs() {
                all_outputs_off = all_outputs_off
                    && output
                        .user_data()
                        .get::<Mutex<OutputZoomState>>()
                        .unwrap()
                        .lock()
                        .unwrap()
                        .refresh();
            }

            if all_outputs_off {
                self.zoom_state.take();
            }
        }

        self.workspaces
            .refresh(workspace_state, xdg_activation_state);

        for output in self.outputs() {
            let mut map = layer_map_for_output(output);
            map.cleanup();
        }

        self.override_redirect_windows.retain(|or| or.alive());
        self.override_redirect_windows
            .iter()
            .for_each(|or| or.refresh());

        self.pending_layers
            .retain(|pending| pending.surface.alive());
        self.pending_windows
            .retain(|pending| pending.surface.alive());
    }

    pub fn update_pointer_position(&mut self, location: Point<f64, Local>, output: &Output) {
        for (o, set) in self.workspaces.sets.iter_mut() {
            if o == output {
                set.sticky_layer.update_pointer_position(Some(location));
                for (i, workspace) in set.workspaces.iter_mut().enumerate() {
                    if i == set.active {
                        workspace
                            .update_pointer_position(Some(location), self.overview_mode.clone());
                    } else {
                        workspace.update_pointer_position(None, self.overview_mode.clone());
                    }
                }
            } else {
                set.sticky_layer.update_pointer_position(None);
                for workspace in &mut set.workspaces {
                    workspace.update_pointer_position(None, self.overview_mode.clone());
                }
            }
        }
    }

    pub fn remap_unfullscreened_window(
        &mut self,
        surface: CosmicSurface,
        mut state: Option<FullscreenRestoreState>,
        loop_handle: &LoopHandle<'static, State>,
    ) -> CosmicMapped {
        if let Some(FullscreenRestoreState::Stack { state: stack_state }) = &state {
            if let Some(mapped) = self.mapped().find(|m| **m == stack_state.stack)
                && let Some(stack) = mapped.stack_ref()
            {
                let idx = stack_state.idx.min(stack.len());
                stack.add_window(surface, Some(idx), None);
                return mapped.clone();
            } else {
                state = None;
            }
        }

        let window = if state.as_ref().is_some_and(|s| s.was_stack()) {
            CosmicMapped::from(CosmicStack::new(
                std::iter::once(surface),
                loop_handle.clone(),
                self.theme.clone(),
                self.appearance_conf,
            ))
        } else {
            CosmicMapped::from(CosmicWindow::new(
                surface,
                loop_handle.clone(),
                self.theme.clone(),
                self.appearance_conf,
            ))
        };

        if let Some(FullscreenRestoreState::Sticky { output, state, .. }) = &state {
            let output = output
                .upgrade()
                .unwrap_or_else(|| self.seats.last_active().active_output());
            toplevel_enter_output(&window.active_window(), &output);
            let set = self
                .workspaces
                .sets
                .get_mut(&output)
                .or(self.workspaces.backup_set.as_mut())
                .unwrap();
            set.sticky_layer.map_internal(
                window.clone(),
                Some(state.geometry.loc),
                Some(state.geometry.size.as_logical()),
                Some(set.output.geometry().to_local(&set.output)),
            );
            // WMDE: `map_internal` places the window as a floating one, so the snap has to be
            // restated after it. `snap_to_cell` and not `restore_snap`: this is a freshly built
            // `CosmicMapped` with an empty `last_geometry`, and `state.geometry` - the pre-snap
            // size `unmap` restored on the way into fullscreen - is what has to go in there.
            if let Some(corners) = state.was_snapped {
                set.sticky_layer.snap_to_cell(&window, &corners);
            }
            return window;
        }

        let seat = self.seats.last_active();
        let workspace = match &state {
            Some(FullscreenRestoreState::Floating { workspace, .. })
            | Some(FullscreenRestoreState::Tiling { workspace, .. }) => {
                let workspace = self.workspaces.space_for_handle_mut(workspace);
                let workspace = match workspace {
                    Some(workspace) => workspace,
                    None => self.workspaces.active_mut(&seat.active_output()).unwrap(),
                };
                toplevel_enter_output(&window.active_window(), &workspace.output);
                toplevel_enter_workspace(&window.active_window(), &workspace.handle);

                workspace
            }
            None => self.workspaces.active_mut(&seat.active_output()).unwrap(),
            Some(FullscreenRestoreState::Sticky { .. } | FullscreenRestoreState::Stack { .. }) => {
                unreachable!()
            }
        };
        let fullscreen_geometry = workspace.output.geometry().to_local(&workspace.output);

        match state {
            None => {
                toplevel_enter_output(&window.active_window(), &workspace.output);
                toplevel_enter_workspace(&window.active_window(), &workspace.handle);

                // WMDE: a window of one size is never tiled.
                if workspace.tiling_enabled && !window.has_fixed_size() {
                    workspace.tiling_layer.remap(
                        window.clone(),
                        Some(fullscreen_geometry),
                        None,
                        Some(workspace.focus_stack.get(seat).iter()),
                    );
                } else {
                    workspace.floating_layer.map_internal(
                        window.clone(),
                        None,
                        None,
                        Some(fullscreen_geometry),
                    );
                }
            }
            Some(FullscreenRestoreState::Floating {
                state:
                    FloatingRestoreData {
                        was_maximized,
                        was_snapped,
                        geometry,
                        ..
                    },
                ..
            }) => {
                workspace.floating_layer.map_internal(
                    window.clone(),
                    Some(geometry.loc),
                    Some(geometry.size.as_logical()),
                    Some(fullscreen_geometry),
                );
                if was_maximized {
                    let mut state = window.maximized_state.lock().unwrap();
                    *state = Some(MaximizedState {
                        original_geometry: geometry,
                        original_layer: ManagedLayer::Floating,
                        original_snapped: was_snapped,
                    });
                    std::mem::drop(state);
                    workspace.floating_layer.map_maximized(
                        window.clone(),
                        fullscreen_geometry,
                        true,
                    );
                } else if let Some(corners) = was_snapped {
                    workspace.floating_layer.snap_to_cell(&window, &corners);
                }
            }
            Some(FullscreenRestoreState::Tiling {
                state:
                    TilingRestoreData {
                        state,
                        was_maximized,
                    },
                ..
            }) => {
                if workspace.tiling_enabled {
                    let focus_stack = workspace.focus_stack.get(seat);
                    workspace.tiling_layer.remap(
                        window.clone(),
                        Some(fullscreen_geometry),
                        state,
                        Some(focus_stack.iter()),
                    );
                    if was_maximized {
                        let previous_geometry =
                            workspace.tiling_layer.element_geometry(&window).unwrap();
                        let mut state = window.maximized_state.lock().unwrap();
                        *state = Some(MaximizedState {
                            original_geometry: previous_geometry,
                            original_layer: ManagedLayer::Tiling,
                            original_snapped: None,
                        });
                        std::mem::drop(state);
                        workspace.floating_layer.map_maximized(
                            window.clone(),
                            fullscreen_geometry,
                            true,
                        );
                    }
                } else {
                    workspace.floating_layer.map_internal(
                        window.clone(),
                        None,
                        None,
                        Some(fullscreen_geometry),
                    );

                    if was_maximized {
                        let geometry = workspace.floating_layer.element_geometry(&window).unwrap();
                        let mut state = window.maximized_state.lock().unwrap();
                        *state = Some(MaximizedState {
                            original_geometry: geometry,
                            original_layer: ManagedLayer::Floating,
                            original_snapped: None,
                        });
                        std::mem::drop(state);
                        workspace.floating_layer.map_maximized(
                            window.clone(),
                            fullscreen_geometry,
                            true,
                        );
                    }
                }
            }
            Some(FullscreenRestoreState::Sticky { .. } | FullscreenRestoreState::Stack { .. }) => {
                unreachable!()
            }
        }

        window
    }

    #[must_use]
    pub fn map_window(
        &mut self,
        window: &CosmicSurface,
        toplevel_info: &mut ToplevelInfoState<State, CosmicSurface>,
        workspace_state: &mut WorkspaceState<State>,
        loop_handle: &LoopHandle<'static, State>,
    ) -> Option<KeyboardFocusTarget> {
        let pos = self
            .pending_windows
            .iter()
            .position(|pending| &pending.surface == window)
            .unwrap();
        let PendingWindow {
            surface: window,
            seat,
            fullscreen: output,
            minimized: should_be_minimized,
            maximized: should_be_maximized,
            sticky: mut should_be_sticky,
        } = self.pending_windows.remove(pos);

        if !should_be_sticky
            && let Some(toplevel) = window.0.toplevel()
            && let Some(parent) = toplevel.parent()
            && let Some(elem) = self.element_for_surface(&parent)
        {
            should_be_sticky = self
                .workspaces
                .sets
                .values()
                .any(|set| set.sticky_layer.mapped().any(|m| m == elem));
        };

        let pending_activation = self.pending_activations.remove(&(&window).into());
        let should_be_fullscreen = output.is_some();
        let parent_placement = (!should_be_fullscreen)
            .then(|| self.parent_of(&window))
            .flatten()
            .and_then(|parent| {
                let surface = parent.wl_surface()?;
                let (handle, parent_output) = match self.workspace_for_surface(&surface) {
                    Some((handle, output)) => (Some(handle), output),
                    None => (None, self.visible_output_for_surface(&surface)?.clone()),
                };
                let anchor = window
                    .is_modal_dialog()
                    .then(|| self.focused_geometry(&parent))
                    .flatten();
                Some((handle, parent_output, anchor))
            });

        let (workspace_handle, mut output, parent_geometry) = match parent_placement {
            Some(placement) => placement,
            None => {
                let handle = match pending_activation {
                    Some(ActivationContext::Workspace(handle)) => Some(handle),
                    _ => None,
                };
                (handle, output.unwrap_or_else(|| seat.active_output()), None)
            }
        };

        // this is beyond stupid, just to make the borrow checker happy
        let workspace = if let Some(handle) = workspace_handle.filter(|handle| {
            self.workspaces
                .spaces()
                .any(|space| &space.handle == handle)
        }) {
            self.workspaces
                .spaces_mut()
                .find(|space| space.handle == handle)
                .unwrap()
        } else {
            self.workspaces.active_mut(&output).unwrap() // a seat's active output always has a workspace
        };
        if output != workspace.output {
            output = workspace.output.clone();
        }

        let active_handle = self.active_space(&output).unwrap().handle;
        let modal_anchor = parent_geometry.map(|geometry| geometry.to_local(&output));
        let workspace = if let Some(handle) = workspace_handle.filter(|handle| {
            self.workspaces
                .spaces()
                .any(|space| &space.handle == handle)
        }) {
            self.workspaces
                .spaces_mut()
                .find(|space| space.handle == handle)
                .unwrap()
        } else {
            self.workspaces.active_mut(&output).unwrap()
        };

        toplevel_info.new_toplevel(&window, workspace_state);
        toplevel_enter_output(&window, &output);
        toplevel_enter_workspace(&window, &workspace.handle);

        let mut workspace_state = workspace_state.update();

        let workspace_output = workspace.output.clone();
        let was_activated = workspace_handle.is_some()
            && (workspace_output != seat.active_output() || active_handle != workspace.handle);
        let workspace_handle = workspace.handle;
        let is_dialog = layout::is_dialog(&window);
        let floating_exception = layout::has_floating_exception(&self.tiling_exceptions, &window);

        if should_be_fullscreen {
            workspace.map_fullscreen(&window, &seat, None, None);
            if was_activated {
                workspace_state.add_workspace_state(&workspace_handle, WState::Urgent);
            }

            return (workspace_output == seat.active_output() && active_handle == workspace_handle)
                .then_some(KeyboardFocusTarget::Fullscreen(window));
        }

        let maybe_focused = workspace.focus_stack.get(&seat).iter().next().cloned();
        if let Some(FocusTarget::Window(focused)) = maybe_focused
            && let Some(stack) = focused.stack_ref()
            && !is_dialog
            && !should_be_minimized
            && !should_be_maximized
            && !(workspace.is_tiled(&focused.active_window()) && floating_exception)
        {
            stack.add_window(window, None, None);
            if was_activated {
                workspace_state.add_workspace_state(&workspace_handle, WState::Urgent);
            }
            return (workspace_output == seat.active_output() && active_handle == workspace_handle)
                .then_some(KeyboardFocusTarget::Element(focused));
        }

        let mapped = CosmicMapped::from(CosmicWindow::new(
            window.clone(),
            loop_handle.clone(),
            self.theme.clone(),
            self.appearance_conf,
        ));
        #[cfg(feature = "debug")]
        {
            mapped.set_debug(self.debug_active);
        }

        let workspace_empty = workspace.mapped().next().is_none();
        if is_dialog || floating_exception || !workspace.tiling_enabled {
            if let Some(anchor) = modal_anchor {
                workspace
                    .floating_layer
                    .map_centered_on(mapped.clone(), anchor);
            } else {
                workspace.floating_layer.map(mapped.clone(), None);
            }
        } else {
            for mapped in workspace
                .mapped()
                .filter(|m| m.maximized_state.lock().unwrap().is_some())
                .cloned()
                .collect::<Vec<_>>()
                .into_iter()
            {
                workspace.unmaximize_request(&mapped);
            }
            let focus_stack = workspace.focus_stack.get(&seat);
            workspace
                .tiling_layer
                .map(mapped.clone(), Some(focus_stack.iter()), None);
        }

        if should_be_sticky {
            self.toggle_sticky(&seat, &mapped);
        }

        if should_be_maximized {
            self.maximize_request(&mapped, &seat, false, loop_handle, ModalBehavior::Ignore);
        }

        if should_be_minimized {
            self.minimize_request(&window, ModalBehavior::Ignore);
        }

        let new_target = if should_be_minimized {
            None
        } else if (workspace_output == seat.active_output() && active_handle == workspace_handle)
            || should_be_sticky
        {
            // TODO: enforce focus stealing prevention by also checking the same rules as for the else case.
            Some(KeyboardFocusTarget::from(mapped.clone()))
        } else {
            if workspace_empty || was_activated {
                self.append_focus_stack(mapped, &seat);
                workspace_state.add_workspace_state(&workspace_handle, WState::Urgent);
            }
            None
        };

        let active_space = self.active_space(&output).unwrap();
        for mapped in active_space.mapped() {
            self.update_reactive_popups(mapped);
        }

        new_target
    }

    pub fn map_override_redirect(&mut self, window: X11Surface) {
        let geo = window.geometry();
        for (output, overlap) in self.outputs().cloned().filter_map(|o| {
            o.geometry()
                .as_logical()
                .intersection(geo)
                .map(|overlap| (o, overlap))
        }) {
            window.output_enter(&output, overlap);
        }

        self.override_redirect_windows.push(window);
    }

    #[must_use]
    pub fn map_layer(&mut self, layer_surface: &LayerSurface) -> Option<KeyboardFocusTarget> {
        let pos = self
            .pending_layers
            .iter()
            .position(|pending| &pending.surface == layer_surface)
            .unwrap();
        let pending = self.pending_layers.remove(pos);

        // WMDE: an on-demand surface takes the keyboard as it appears only when it is anchored to
        // no edge, a dialog in the middle of the screen. A panel or a dock is anchored to an edge,
        // and maps its surfaces anew on every change of its layout and whenever a monitor comes:
        // each time it took the focus from the window in use. Its exclusive zone cannot tell it
        // apart, it is set only after the first commit. An exclusive surface still takes it.
        let wants_focus = {
            with_states(pending.surface.wl_surface(), |states| {
                let mut state = states.cached_state.get::<LayerSurfaceCachedState>();
                let current = state.current();
                matches!(current.layer, Layer::Top | Layer::Overlay)
                    && match current.keyboard_interactivity {
                        KeyboardInteractivity::Exclusive => true,
                        KeyboardInteractivity::OnDemand => current.anchor.is_empty(),
                        KeyboardInteractivity::None => false,
                    }
            })
        };

        {
            let mut map = layer_map_for_output(&pending.output);
            map.map_layer(&pending.surface).unwrap();
        }
        for workspace in self.workspaces.spaces_mut() {
            workspace.tiling_layer.recalculate();
        }

        wants_focus.then(|| pending.surface.into())
    }

    pub fn unmap_surface<S>(
        &mut self,
        surface: &S,
        seat: &Seat<State>,
        toplevel_info: &mut ToplevelInfoState<State, CosmicSurface>,
    ) -> Option<PendingWindow>
    where
        CosmicSurface: PartialEq<S>,
    {
        // the focus stack may hold an unrelated window above the parent of a closing modal dialog
        let seats = self.seats.iter().cloned().collect::<Vec<_>>();
        for seat in seats {
            if let Some(parent) = self.modal_parent_to_refocus(surface, &seat) {
                self.pending_focus_overrides.push(PendingFocusOverride {
                    seat,
                    surface: parent,
                });
            }
        }

        for set in self
            .workspaces
            .sets
            .values_mut()
            .chain(self.workspaces.backup_set.as_mut())
        {
            let sticky_res = set.sticky_layer.mapped().find_map(|m| {
                m.windows()
                    .position(|(s, _)| &s == surface)
                    .map(|idx| (idx, m.clone()))
            });
            let surface = if let Some((idx, mapped)) = sticky_res {
                if let Some(stack) = mapped.stack_ref() {
                    stack.remove_idx(idx)
                } else {
                    set.sticky_layer.unmap(&mapped, None);
                    Some(mapped.active_window())
                }
            } else if let Some(idx) = set
                .minimized_windows
                .iter()
                .position(|w| w.windows().any(|s| &s == surface))
            {
                if let Some(stack) = set
                    .minimized_windows
                    .get_mut(idx)
                    .unwrap()
                    .mapped_mut()
                    .and_then(|m| m.stack_ref())
                {
                    let idx = stack.surfaces().position(|s| &s == surface);
                    idx.and_then(|idx| stack.remove_idx(idx))
                } else {
                    Some(
                        set.minimized_windows
                            .remove(idx)
                            .mapped()
                            .unwrap()
                            .active_window(),
                    )
                }
            } else if let Some((surface, _)) = set
                .workspaces
                .iter_mut()
                .find_map(|w| w.unmap_surface(surface))
            {
                Some(surface)
            } else {
                None
            };

            if let Some(surface) = surface {
                toplevel_info.remove_toplevel(&surface);
                return Some(PendingWindow {
                    surface,
                    seat: seat.clone(),
                    fullscreen: None,
                    minimized: false,
                    maximized: false,
                    sticky: false,
                });
            }
        }

        None
    }

    pub fn move_current(
        &mut self,
        seat: &Seat<State>,
        to: (&Output, Option<usize>),
        follow: bool,
        direction: Option<Direction>,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        evlh: &LoopHandle<'static, State>,
    ) -> Result<Option<(KeyboardFocusTarget, Point<i32, Global>)>, InvalidWorkspaceIndex> {
        let (to_output, to_idx) = to;
        let to_idx = to_idx.unwrap_or(self.workspaces.active_num(to_output).1);
        let from_output = seat.focused_or_active_output();
        let from_idx = self.workspaces.active_num(&from_output).1;

        if &from_output == to_output && to_idx == self.workspaces.active_num(&from_output).1 {
            return Ok(None);
        }

        if &from_output == to_output
            && to_idx.checked_sub(1).is_some_and(|idx| idx == from_idx)
            && to_idx == self.workspaces.len(to_output) - 1
            && self
                .workspaces
                .get(from_idx, &from_output)
                .is_some_and(|w| w.len() == 1)
            && self
                .workspaces
                .get(to_idx, to_output)
                .is_some_and(|w| w.is_empty())
        {
            return Err(InvalidWorkspaceIndex);
        }

        let to = self
            .workspaces
            .get(to_idx, to_output)
            .map(|ws| ws.handle)
            .ok_or(InvalidWorkspaceIndex)?;

        let from_workspace = self
            .workspaces
            .active_mut(&from_output)
            .ok_or(InvalidWorkspaceIndex)?;
        let from = from_workspace.handle;

        match seat.get_keyboard().unwrap().current_focus() {
            Some(KeyboardFocusTarget::Group(WindowGroup {
                node, focus_stack, ..
            })) => {
                let new_pos = if follow {
                    seat.set_active_output(to_output);
                    self.workspaces
                        .idx_for_handle(to_output, &to)
                        .and_then(|to_idx| {
                            self.activate(
                                to_output,
                                to_idx,
                                WorkspaceDelta::new_shortcut(),
                                workspace_state,
                            )
                            .ok()
                        })
                } else {
                    None
                };

                let spaces = self.workspaces.spaces_mut();
                let (mut from_w, mut other_w) = spaces.partition::<Vec<_>, _>(|w| w.handle == from);
                if let Some(from_workspace) = from_w.get_mut(0)
                    && let Some(to_workspace) = other_w.iter_mut().find(|w| w.handle == to)
                {
                    {
                        let mut stack = to_workspace.focus_stack.get_mut(seat);
                        for elem in focus_stack.iter().flat_map(|node_id| {
                            from_workspace.tiling_layer.element_for_node(node_id)
                        }) {
                            stack.append(elem.clone());
                        }
                    }

                    if to_workspace.tiling_enabled {
                        for mapped in to_workspace
                            .mapped()
                            .filter(|m| m.maximized_state.lock().unwrap().is_some())
                            .cloned()
                            .collect::<Vec<_>>()
                            .into_iter()
                        {
                            to_workspace.unmaximize_request(&mapped);
                        }
                    }

                    let res = TilingLayout::move_tree(
                        &mut from_workspace.tiling_layer,
                        &mut to_workspace.tiling_layer,
                        &to,
                        seat,
                        to_workspace.focus_stack.get(seat).iter(),
                        NodeDesc {
                            handle: from,
                            node,
                            stack_window: None,
                            focus_stack,
                        },
                        direction,
                    );
                    from_workspace.refresh_focus_stack();
                    to_workspace.refresh_focus_stack();

                    if !to_workspace.tiling_enabled {
                        to_workspace.tiling_enabled = true;
                        for mapped in to_workspace
                            .tiling_layer
                            .mapped()
                            .map(|(mapped, _)| mapped.clone())
                            .collect::<Vec<_>>()
                            .into_iter()
                        {
                            to_workspace.toggle_floating_window(seat, &mapped);
                        }
                        to_workspace.tiling_enabled = false;
                    }

                    return Ok(res.zip(new_pos));
                }

                Ok(None)
            }
            Some(KeyboardFocusTarget::Fullscreen(surface)) => Ok(self.move_window(
                Some(seat),
                &surface,
                &from,
                &to,
                follow,
                direction,
                workspace_state,
                evlh,
            )),
            Some(KeyboardFocusTarget::Element(mapped)) => Ok(self.move_element(
                Some(seat),
                &mapped,
                &from,
                &to,
                follow,
                direction,
                workspace_state,
            )),
            _ => Ok(None),
        }
    }

    #[must_use]
    pub fn move_window(
        &mut self,
        seat: Option<&Seat<State>>,
        window: &CosmicSurface,
        from: &WorkspaceHandle,
        to: &WorkspaceHandle,
        follow: bool,
        direction: Option<Direction>,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        evlh: &LoopHandle<'static, State>,
    ) -> Option<(KeyboardFocusTarget, Point<i32, Global>)> {
        let from_output = self.workspaces.space_for_handle(from)?.output.clone();
        let to_output = self.workspaces.space_for_handle(to)?.output.clone();
        let to_is_tiling = self.workspaces.space_for_handle(to).unwrap().tiling_enabled;

        let from_workspace = self.workspaces.space_for_handle_mut(from).unwrap(); // checked above

        let is_minimized = window.is_minimized();
        let is_fullscreen = from_workspace
            .get_fullscreen_surfaces()
            .any(|f| &f.surface == window);
        let mut window_state = if is_fullscreen {
            let (_, previous_state, previous_geometry) =
                from_workspace.take_fullscreen(window).unwrap();
            WorkspaceRestoreData::Fullscreen(previous_state.zip(previous_geometry).map(
                |(previous_state, previous_geometry)| FullscreenRestoreData {
                    previous_state,
                    previous_geometry,
                },
            ))
        } else {
            from_workspace.unmap_surface(window)?.1
        };

        toplevel_leave_workspace(window, from);
        if from_output != to_output {
            toplevel_leave_output(window, &from_output);
            toplevel_enter_output(window, &to_output);
        }
        toplevel_enter_workspace(window, to);

        // we can't restore to a given position
        if let WorkspaceRestoreData::Tiling(state) = &mut window_state {
            state.state.take();
        }
        // update fullscreen state to restore to the new workspace
        if let WorkspaceRestoreData::Fullscreen(Some(FullscreenRestoreData {
            previous_state: previous,
            ..
        })) = &mut window_state
        {
            // WMDE: a window of one size is never tiled.
            if to_is_tiling && !from_workspace.tiling_enabled && !layout::has_fixed_size(window) {
                *previous = FullscreenRestoreState::Tiling {
                    workspace: *to,
                    state: TilingRestoreData {
                        state: None,
                        was_maximized: previous.was_maximized(),
                    },
                    was_stack: previous.was_stack(),
                };
            } else if let FullscreenRestoreState::Tiling { workspace, .. }
            | FullscreenRestoreState::Floating { workspace, .. } = previous
            {
                *workspace = *to;
            }
        }

        if is_minimized {
            let to_workspace = self.workspaces.space_for_handle_mut(to).unwrap(); // checked above
            let minimized_window = match window_state {
                WorkspaceRestoreData::Floating(previous) => {
                    let window = CosmicMapped::from(CosmicWindow::new(
                        window.clone(),
                        evlh.clone(),
                        self.theme.clone(),
                        self.appearance_conf,
                    ));
                    window.set_minimized(true);
                    MinimizedWindow::Floating { window, previous }
                }
                WorkspaceRestoreData::Tiling(previous) => {
                    let window = CosmicMapped::from(CosmicWindow::new(
                        window.clone(),
                        evlh.clone(),
                        self.theme.clone(),
                        self.appearance_conf,
                    ));
                    window.set_minimized(true);
                    MinimizedWindow::Tiling { window, previous }
                }
                WorkspaceRestoreData::Fullscreen(previous) => {
                    window.set_minimized(true);
                    MinimizedWindow::Fullscreen {
                        surface: window.clone(),
                        previous,
                    }
                }
                _ => {
                    unreachable!()
                } // MinimizedWindow always has restore data
            };
            to_workspace.minimized_windows.push(minimized_window);
            return None;
        }

        for mapped in from_workspace
            .mapped()
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
        {
            self.update_reactive_popups(&mapped);
        }

        let new_pos = if follow {
            if let Some(seat) = seat {
                seat.set_active_output(&to_output);
            }
            self.workspaces
                .idx_for_handle(&to_output, to)
                .and_then(|to_idx| {
                    self.activate(
                        &to_output,
                        to_idx,
                        WorkspaceDelta::new_shortcut(),
                        workspace_state,
                    )
                    .ok()
                })
        } else {
            None
        };

        let to_workspace = self.workspaces.space_for_handle_mut(to).unwrap(); // checked above
        let to_mapped = to_workspace.mapped().cloned().collect::<Vec<_>>();
        // WMDE: a window of one size is never tiled.
        let tiles = to_workspace.tiling_enabled && !layout::has_fixed_size(window);

        let focus_target: KeyboardFocusTarget =
            if !matches!(window_state, WorkspaceRestoreData::Fullscreen(_)) && !tiles {
                let mapped = CosmicMapped::from(CosmicWindow::new(
                    window.clone(),
                    evlh.clone(),
                    self.theme.clone(),
                    self.appearance_conf,
                ));
                let position = match window_state {
                    WorkspaceRestoreData::Floating(data) => Some(
                        data.position_relative(to_workspace.output.geometry().size.as_logical()),
                    ),
                    _ => None,
                };
                to_workspace.floating_layer.map(mapped.clone(), position);
                mapped.into()
            } else if !matches!(window_state, WorkspaceRestoreData::Fullscreen(_)) && tiles {
                let mapped = CosmicMapped::from(CosmicWindow::new(
                    window.clone(),
                    evlh.clone(),
                    self.theme.clone(),
                    self.appearance_conf,
                ));
                for mapped in to_workspace
                    .mapped()
                    .filter(|m| m.maximized_state.lock().unwrap().is_some())
                    .cloned()
                    .collect::<Vec<_>>()
                    .into_iter()
                {
                    to_workspace.unmaximize_request(&mapped);
                }
                let focus_stack = seat.map(|seat| to_workspace.focus_stack.get(seat));
                to_workspace.tiling_layer.map(
                    mapped.clone(),
                    focus_stack.as_ref().map(|x| x.iter()),
                    direction,
                );
                mapped.into()
            } else if let WorkspaceRestoreData::Fullscreen(previous) = window_state {
                to_workspace.map_fullscreen(
                    window,
                    None,
                    previous.clone().map(|p| p.previous_state),
                    previous.map(|p| p.previous_geometry),
                );
                window.clone().into()
            } else {
                unreachable!() // TODO: sticky
            };

        for mapped in to_mapped.into_iter() {
            self.update_reactive_popups(&mapped);
        }

        new_pos.map(|pos| (focus_target, pos))
    }

    /// WMDE: takes `output` out of the workspaces, unplugged or turned off in the display
    /// settings alike. The windows of the workspace it showed join the workspace shown on the
    /// output that takes them, as Windows moves the windows of a disconnected display.
    pub fn remove_output(
        &mut self,
        output: &Output,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        xdg_activation_state: &XdgActivationState,
        evlh: &LoopHandle<'static, State>,
    ) {
        let shown = self
            .workspaces
            .sets
            .get(output)
            .map(|set| set.workspaces[set.active].handle);
        self.workspaces.remove_output(
            output,
            self.seats.iter(),
            workspace_state,
            xdg_activation_state,
        );
        if let Some(shown) = shown {
            self.merge_into_active_workspace(&shown, workspace_state, evlh);
        }
        // `Workspaces::remove_output` forgets the focused output of a seat focused on `output`.
        // A window that kept the keyboard through the merge gives `refresh_focus` nothing to
        // fix, so the seat would stay without one, and every action that needs it (fullscreen,
        // move to a workspace, floating) would do nothing until the focus moved.
        for seat in self.seats.iter() {
            if seat.focused_output().is_none() {
                seat.set_focused_output(self.get_output_for_focus(seat).as_ref());
            }
        }
    }

    /// WMDE: moves every window of workspace `from` onto the active workspace of the output
    /// `from` is on. Floating windows keep their place, minimized ones stay minimized,
    /// fullscreen ones stay fullscreen, and the window holding the keyboard keeps it. Nothing
    /// happens when `from` is that active workspace.
    pub fn merge_into_active_workspace(
        &mut self,
        from: &WorkspaceHandle,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        evlh: &LoopHandle<'static, State>,
    ) {
        let Some(output) = self
            .workspaces
            .space_for_handle(from)
            .map(|w| w.output.clone())
        else {
            return;
        };
        let Some(to) = self.active_space(&output).map(|w| w.handle) else {
            return;
        };
        if to == *from {
            return;
        }

        let from_workspace = self.workspaces.space_for_handle_mut(from).unwrap();
        // Taken as they are: `move_element` would unminimize them.
        let minimized = std::mem::take(&mut from_workspace.minimized_windows);
        let fullscreen = from_workspace
            .get_fullscreen_surfaces()
            .map(|f| f.surface.clone())
            .collect::<Vec<_>>();
        let mapped = from_workspace.mapped().cloned().collect::<Vec<_>>();

        for element in &mapped {
            let _ = self.move_element(None, element, from, &to, false, None, workspace_state);
        }
        for surface in &fullscreen {
            let _ = self.move_window(None, surface, from, &to, false, None, workspace_state, evlh);
        }

        let to_workspace = self.workspaces.space_for_handle_mut(&to).unwrap();
        for window in &minimized {
            for surface in window.windows() {
                toplevel_leave_workspace(&surface, from);
                toplevel_enter_workspace(&surface, &to);
            }
        }
        to_workspace.minimized_windows.extend(minimized);

        for seat in self.seats.iter() {
            let focused = match seat.get_keyboard().and_then(|k| k.current_focus()) {
                Some(KeyboardFocusTarget::Element(element)) if mapped.contains(&element) => {
                    FocusTarget::Window(element)
                }
                Some(KeyboardFocusTarget::Fullscreen(surface)) if fullscreen.contains(&surface) => {
                    FocusTarget::Fullscreen(surface)
                }
                _ => continue,
            };
            to_workspace.focus_stack.get_mut(seat).append(focused);
        }
    }

    #[must_use]
    pub fn move_element(
        &mut self,
        seat: Option<&Seat<State>>,
        mapped: &CosmicMapped,
        from: &WorkspaceHandle,
        to: &WorkspaceHandle,
        follow: bool,
        direction: Option<Direction>,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Option<(KeyboardFocusTarget, Point<i32, Global>)> {
        let from_output = self.workspaces.space_for_handle(from)?.output.clone();
        let to_output = self.workspaces.space_for_handle(to)?.output.clone();

        let from_workspace = self.workspaces.space_for_handle_mut(from).unwrap(); // checked above
        let window_state = from_workspace.unmap_element(mapped)?;
        let elements = from_workspace.mapped().cloned().collect::<Vec<_>>();

        for (toplevel, _) in mapped.windows() {
            toplevel_leave_workspace(&toplevel, from);
            if from_output != to_output {
                toplevel_leave_output(&toplevel, &from_output);
            }
        }
        for mapped in elements.into_iter() {
            self.update_reactive_popups(&mapped);
        }
        let new_pos = if follow {
            if let Some(seat) = seat {
                seat.set_active_output(&to_output);
            }
            self.workspaces
                .idx_for_handle(&to_output, to)
                .and_then(|to_idx| {
                    self.activate(
                        &to_output,
                        to_idx,
                        WorkspaceDelta::new_shortcut(),
                        workspace_state,
                    )
                    .ok()
                })
        } else {
            None
        };

        let to_workspace = self.workspaces.space_for_handle_mut(to).unwrap(); // checked above
        // WMDE: a window of one size is never tiled.
        if !to_workspace.tiling_enabled || mapped.has_fixed_size() {
            let (position, was_maximized, was_snapped) = match &window_state {
                WorkspaceRestoreData::Floating(data) => (
                    Some(data.position_relative(to_workspace.output.geometry().size.as_logical())),
                    data.was_maximized,
                    data.was_snapped,
                ),
                _ => (None, false, None),
            };
            to_workspace.floating_layer.map(mapped.clone(), position);
            if was_maximized {
                let geometry = to_workspace
                    .floating_layer
                    .element_geometry(mapped)
                    .unwrap();
                *mapped.maximized_state.lock().unwrap() = Some(MaximizedState {
                    original_geometry: geometry,
                    original_layer: ManagedLayer::Floating,
                    original_snapped: was_snapped,
                });
                to_workspace
                    .floating_layer
                    .map_maximized(mapped.clone(), geometry, false);
            } else if let Some(corners) = was_snapped {
                to_workspace.floating_layer.snap_to_cell(mapped, &corners);
            }
        } else {
            for mapped in to_workspace
                .mapped()
                .filter(|m| m.maximized_state.lock().unwrap().is_some())
                .cloned()
                .collect::<Vec<_>>()
                .into_iter()
            {
                to_workspace.unmaximize_request(&mapped);
            }
            let focus_stack = seat.map(|seat| to_workspace.focus_stack.get(seat));
            to_workspace.tiling_layer.map(
                mapped.clone(),
                focus_stack.as_ref().map(|x| x.iter()),
                direction,
            );
        }

        let focus_target = KeyboardFocusTarget::from(mapped.clone());

        for mapped in to_workspace
            .mapped()
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
        {
            self.update_reactive_popups(&mapped);
        }
        for (toplevel, _) in mapped.windows() {
            if from_output != to_output {
                toplevel_enter_output(&toplevel, &to_output);
            }
            toplevel_enter_workspace(&toplevel, to);
        }

        new_pos.map(|pos| (focus_target, pos))
    }

    pub fn update_reactive_popups(&self, mapped: &CosmicMapped) {
        if let Some(workspace) = self.space_for(mapped)
            && let Some(element_loc) = workspace
                .element_geometry(mapped)
                .map(|geo| geo.loc.to_global(&workspace.output))
        {
            for (window, offset) in mapped.windows() {
                if let Some(toplevel) = window.0.toplevel() {
                    let window_geo_offset = window.geometry().loc.as_global();
                    update_reactive_popups(
                        toplevel,
                        element_loc + offset.as_global() + window_geo_offset,
                        self.outputs(),
                    );
                }
            }
        }
    }

    pub fn menu_request(
        &self,
        is_client_initiated: bool,
        surface: &WlSurface,
        seat: &Seat<State>,
        serial: impl Into<Option<Serial>>,
        location: Point<i32, Logical>,
        target_stack: bool,
        config: &Config,
        evlh: &LoopHandle<'static, State>,
    ) -> Option<(MenuGrab, Focus)> {
        let serial = serial.into();
        let Some(GrabStartData::Pointer(start_data)) =
            check_grab_preconditions(seat, serial, is_client_initiated.then_some(surface))
        else {
            return None; // TODO: an application can send a menu request for a touch event
        };

        let items_for_element = |mapped: &CosmicMapped,
                                 is_tiled: bool,
                                 is_sticky: bool,
                                 tiling_enabled: bool,
                                 edge: ResizeEdge| {
            let is_stacked = mapped.is_stack();

            if target_stack || !is_stacked {
                Box::new(
                    window_items(
                        mapped,
                        is_tiled,
                        is_stacked,
                        is_sticky,
                        tiling_enabled,
                        edge,
                        config,
                    )
                    .collect::<Vec<Item>>()
                    .into_iter(),
                ) as Box<dyn Iterator<Item = Item>>
            } else {
                let (tab, _) = mapped
                    .windows()
                    .find(|(s, _)| s.wl_surface().as_deref() == Some(surface))
                    .unwrap();
                Box::new(
                    tab_items(mapped, &tab, is_tiled, config)
                        .collect::<Vec<Item>>()
                        .into_iter(),
                ) as Box<dyn Iterator<Item = Item>>
            }
        };

        let (global_position, menu_items) = if let Some((set, mapped, relative_loc)) =
            self.workspaces.sets.values().find_map(|set| {
                set.sticky_layer
                    .mapped()
                    .find_map(|m| {
                        m.windows()
                            .find(|(w, _)| w == surface)
                            .map(|(_, loc)| (m, loc))
                    })
                    .map(|(mapped, relative_loc)| (set, mapped, relative_loc))
            }) {
            let output = set.output.clone();
            let global_position = (set.sticky_layer.element_geometry(mapped).unwrap().loc
                + relative_loc.as_local()
                + location.as_local())
            .to_global(&output);
            (
                global_position,
                items_for_element(mapped, false, true, false, ResizeEdge::all()),
            )
        } else if let Some((workspace, output)) = self.workspace_for_surface(surface) {
            let workspace = self.workspaces.space_for_handle(&workspace).unwrap();

            if let Some(fs) = workspace
                .get_fullscreen_surfaces()
                .find(|f| &f.surface == surface)
            {
                let window = &fs.surface;
                let global_position = (workspace.fullscreen_geometry_for(fs).loc
                    + location.as_local())
                .to_global(&output);

                (
                    global_position,
                    Box::new(fullscreen_items(window, config)) as Box<dyn Iterator<Item = Item>>,
                )
            } else {
                let mapped = workspace.element_for_surface(surface)?;
                let elem_geo = workspace.element_geometry(mapped)?;
                let relative_loc = mapped.active_window_geometry().loc;
                let global_position =
                    (elem_geo.loc + relative_loc.as_local() + location.as_local())
                        .to_global(&output);
                let is_tiled = workspace.is_tiled(&mapped.active_window());
                let edge = if is_tiled {
                    mapped
                        .tiling_node_id
                        .lock()
                        .unwrap()
                        .clone()
                        .map(|node_id| {
                            TilingLayout::possible_resizes(workspace.tiling_layer.tree(), node_id)
                        })
                        .unwrap_or(ResizeEdge::empty())
                } else {
                    ResizeEdge::all()
                };

                (
                    global_position,
                    items_for_element(mapped, is_tiled, false, workspace.tiling_enabled, edge),
                )
            }
        } else {
            return None;
        };

        let mut theme = self.theme.clone();
        theme.transparent = theme.cosmic().frosted_windows;
        let grab = MenuGrab::new(
            GrabStartData::Pointer(start_data),
            seat,
            menu_items,
            global_position,
            MenuAlignment::CORNER,
            None,
            evlh.clone(),
            theme,
        );

        Some((grab, Focus::Keep))
    }

    /// WMDE: where the pointer sits across the window it grabbed, as `0.0..=1.0`.
    ///
    /// Used to keep the pointer at the same relative point after a snapped window is restored to
    /// its own size. This used to divide the pointer position by the window's RIGHT EDGE, which
    /// only gives the right answer for a window whose left edge is at zero - so dragging out of a
    /// left-half snap looked fine while the centre third threw the window sideways.
    fn grab_ratio(pointer_x: f64, elem_x: i32, elem_w: i32) -> f64 {
        if elem_w <= 0 {
            return 0.5;
        }
        ((pointer_x - elem_x as f64) / elem_w as f64).clamp(0.0, 1.0)
    }

    pub fn move_request(
        &mut self,
        surface: &WlSurface,
        seat: &Seat<State>,
        serial: impl Into<Option<Serial>>,
        release: ReleaseMode,
        move_out_of_stack: bool,
        config: &Config,
        evlh: &LoopHandle<'static, State>,
        client_initiated: bool,
        modal: ModalBehavior,
    ) -> Option<(MoveGrab, Focus)> {
        if self.overview_mode().0.is_active() {
            return None;
        }

        let serial = serial.into();
        let mut element_geo = None;

        let mut start_data =
            check_grab_preconditions(seat, serial, client_initiated.then_some(surface))?;
        if self.block_by_modal_child(surface, modal) {
            return None;
        }

        if client_initiated
            && start_data.distance(seat.get_pointer().unwrap().current_location()) < 1.
        {
            return Some((
                MoveGrab::delayed(
                    start_data,
                    surface,
                    seat,
                    serial,
                    release,
                    move_out_of_stack,
                    modal,
                ),
                Focus::Keep,
            ));
        }

        let maybe_fullscreen_workspace = self
            .workspaces
            .spaces_mut()
            .find(|w| w.get_fullscreen_surfaces().any(|f| &f.surface == surface));
        if let Some(workspace) = maybe_fullscreen_workspace {
            let fs = workspace
                .get_fullscreen_surfaces()
                .find(|f| &f.surface == surface)
                .unwrap();
            element_geo = Some(workspace.fullscreen_geometry_for(fs));
            let (surface, state, _) = workspace.remove_fullscreen_surface(surface).unwrap();
            self.remap_unfullscreened_window(surface, state, evlh);
        };

        let old_mapped = self.element_for_surface(surface).cloned()?;
        if old_mapped.is_minimized() {
            return None;
        }

        let (window, _) = old_mapped
            .windows()
            .find(|(w, _)| w.wl_surface().as_deref() == Some(surface))
            .unwrap();

        let mapped = if move_out_of_stack {
            let new_mapped: CosmicMapped = CosmicWindow::new(
                window.clone(),
                evlh.clone(),
                self.theme.clone(),
                self.appearance_conf,
            )
            .into();
            if old_mapped.is_maximized(false) {
                new_mapped.set_maximized(false);
            }
            start_data.set_focus(new_mapped.focus_under(
                (0., 0.).into(),
                WindowSurfaceType::ALL,
                seat,
            ));
            new_mapped
        } else {
            old_mapped.clone()
        };

        if move_out_of_stack {
            // Update focus stack to set focus to the window being dragged out of
            // the stack.
            if let Some(workspace) = self.space_for_mut(&old_mapped) {
                let mut stack = workspace.focus_stack.get_mut(seat);
                stack.append(mapped.clone());
            }
        }

        let trigger = match &start_data {
            GrabStartData::Pointer(start_data) => Trigger::Pointer(start_data.button),
            GrabStartData::Touch(start_data) => Trigger::Touch(start_data.slot),
            GrabStartData::TabletTool { tool, data } => Trigger::Tool(tool.clone(), data.trigger),
        };
        let active_hint = if config.cosmic_conf.active_hint {
            self.theme.cosmic().active_hint as u8
        } else {
            0
        };
        let pointer = seat.get_pointer().unwrap();
        let pos = pointer.current_location().as_global();

        let cursor_output = if let Some(output) = self
            .outputs()
            .find(|output| {
                output
                    .geometry()
                    .as_logical()
                    .overlaps_or_touches(Rectangle::new(
                        start_data.location().to_i32_floor(),
                        (0, 0).into(),
                    ))
            })
            .cloned()
        {
            output
        } else {
            seat.active_output()
        };

        // WMDE: the last element is where a snapped or maximized window was drawn and the size
        // it gets back, so the move grab can ease between them instead of jumping.
        let (initial_window_location, layer, workspace_handle, restore_from) =
            if let Some(workspace) = self.space_for_mut(&old_mapped) {
                let elem_geo = element_geo.or_else(|| workspace.element_geometry(&old_mapped))?;
                let mut initial_window_location = elem_geo.loc.to_global(workspace.output());

                let mut new_size = if old_mapped.maximized_state.lock().unwrap().is_some() {
                    // If surface is maximized then unmaximize it
                    workspace
                        .unmaximize_request(&old_mapped)
                        .map(|geo| geo.size.as_logical())
                } else {
                    None
                };

                let layer = if if mapped == old_mapped {
                    let was_floating = workspace.floating_layer.unmap(&mapped, None);
                    let was_tiled = workspace
                        .tiling_layer
                        .unmap_as_placeholder(&mapped, PlaceholderType::GrabbedWindow);
                    assert!(was_floating.is_some() != was_tiled.is_some());
                    if was_floating.is_some_and(|geo| geo.size != elem_geo.size) {
                        new_size = was_floating.map(|geo| geo.size.as_logical());
                    }
                    was_tiled.is_some()
                } else {
                    workspace
                        .tiling_layer
                        .mapped()
                        .any(|(m, _)| m == &old_mapped)
                } {
                    ManagedLayer::Tiling
                } else {
                    ManagedLayer::Floating
                };

                // if this changed the width, the window was tiled in floating mode
                let mut restore_from = None;
                if let Some(new_size) = new_size {
                    let output = workspace.output();
                    let ratio =
                        Self::grab_ratio(pos.to_local(output).x, elem_geo.loc.x, elem_geo.size.w);

                    initial_window_location = Point::from((
                        pos.x - (new_size.w as f64 * ratio),
                        pos.y - MOVE_GRAB_Y_OFFSET,
                    ))
                    .to_i32_round();
                    // A tiling grab shrinks the window itself, it gets no restore.
                    if layer != ManagedLayer::Tiling {
                        restore_from = Some((elem_geo.to_global(output), new_size));
                    }
                }

                (
                    initial_window_location,
                    layer,
                    workspace.handle,
                    restore_from,
                )
            } else {
                let sticky_layer = self
                    .workspaces
                    .sets
                    .get_mut(&cursor_output)
                    .filter(|set| set.sticky_layer.mapped().any(|m| m == &old_mapped))
                    .map(|set| &mut set.sticky_layer)?;
                let elem_geo = sticky_layer.element_geometry(&old_mapped).unwrap();
                let mut initial_window_location = elem_geo.loc.to_global(&cursor_output);

                let mut new_size =
                    if let Some(state) = old_mapped.maximized_state.lock().unwrap().take() {
                        // If surface is maximized then unmaximize it
                        old_mapped.set_maximized(false);
                        let new_size = state.original_geometry.size.as_logical();
                        sticky_layer.map_internal(
                            mapped.clone(),
                            Some(state.original_geometry.loc),
                            Some(new_size),
                            None,
                        );

                        Some(new_size)
                    } else {
                        None
                    };

                if mapped == old_mapped
                    && let Some(geo) = sticky_layer.unmap(&mapped, None)
                    && geo.size != elem_geo.size
                {
                    new_size = Some(geo.size.as_logical());
                }

                let mut restore_from = None;
                if let Some(new_size) = new_size {
                    let ratio = Self::grab_ratio(
                        pos.to_local(&cursor_output).x,
                        elem_geo.loc.x,
                        elem_geo.size.w,
                    );
                    initial_window_location = Point::<f64, _>::from((
                        pos.x - (new_size.w as f64 * ratio),
                        pos.y - MOVE_GRAB_Y_OFFSET,
                    ))
                    .to_i32_round();
                    restore_from = Some((elem_geo.to_global(&cursor_output), new_size));
                }

                (
                    initial_window_location,
                    ManagedLayer::Sticky,
                    self.active_space(&cursor_output).unwrap().handle,
                    restore_from,
                )
            };

        toplevel_leave_workspace(&window, &workspace_handle);
        toplevel_leave_output(&window, &cursor_output);

        if move_out_of_stack {
            old_mapped.stack_ref().unwrap().remove_window(&window);
            self.workspaces
                .space_for_handle_mut(&workspace_handle)
                .unwrap()
                .refresh();
        }

        mapped.set_activate(true);
        mapped.configure();

        let grab = MoveGrab::new(
            start_data,
            mapped,
            seat,
            initial_window_location,
            cursor_output,
            active_hint,
            config.cosmic_conf.edge_snap_threshold as f64,
            layer,
            release,
            evlh.clone(),
            restore_from,
        );

        if grab.is_tiling_grab() {
            self.set_overview_mode(Some(trigger), evlh.clone());
        }

        Some((grab, Focus::Clear))
    }

    // Just to avoid a longer lived shell reference
    /// Get the window geometry of a keyboard focus target
    pub fn focused_geometry(&self, target: &KeyboardFocusTarget) -> Option<Rectangle<i32, Global>> {
        match target {
            KeyboardFocusTarget::Fullscreen(surface) => surface
                .wl_surface()
                .and_then(|s| self.workspace_for_surface(&s))
                .and_then(|(handle, _)| self.workspaces.space_for_handle(&handle))
                .map(|workspace| {
                    workspace
                        .fullscreen_geometry_for_surface(surface)
                        .to_global(workspace.output())
                }),
            _ => {
                if let Some(element) = self.focused_element(target) {
                    self.element_geometry(&element)
                } else {
                    None
                }
            }
        }
    }

    pub fn element_geometry(&self, mapped: &CosmicMapped) -> Option<Rectangle<i32, Global>> {
        if let Some(set) = self
            .workspaces
            .sets
            .values()
            .find(|set| set.sticky_layer.mapped().any(|m| m == mapped))
        {
            let geometry = set
                .sticky_layer
                .element_geometry(mapped)
                .unwrap()
                .to_global(&set.output);
            Some(geometry)
        } else if let Some(workspace) = self.space_for(mapped) {
            workspace
                .element_geometry(mapped)
                .map(|geometry| geometry.to_global(workspace.output()))
        } else {
            None
        }
    }

    #[must_use]
    pub fn next_focus(&self, direction: FocusDirection, seat: &Seat<State>) -> FocusResult {
        let overview = self.overview_mode().0;
        let Some(target) = seat.get_keyboard().unwrap().current_focus() else {
            return FocusResult::None;
        };
        let output = seat.active_output();

        if matches!(target, KeyboardFocusTarget::Fullscreen(_)) {
            return FocusResult::None;
        }

        let set = self.workspaces.sets.get(&output).unwrap();
        let sticky_layer = &set.sticky_layer;
        let workspace = &set.workspaces[set.active];

        let Some(focused) = (match target {
            KeyboardFocusTarget::Popup(popup) => {
                let Some(toplevel_surface) = (match popup {
                    PopupKind::Xdg(_) => get_popup_toplevel(&popup),
                    PopupKind::InputMethod(_) => unreachable!(),
                }) else {
                    return FocusResult::None;
                };
                sticky_layer
                    .space
                    .elements()
                    .chain(workspace.mapped())
                    .find(|elem| elem.wl_surface().as_deref() == Some(&toplevel_surface))
            }
            KeyboardFocusTarget::Element(elem) => sticky_layer
                .space
                .elements()
                .chain(workspace.mapped())
                .find(|e| *e == &elem),
            KeyboardFocusTarget::Group { .. } => {
                let focus_stack = workspace.focus_stack.get(seat);
                let swap_desc = match overview.active_trigger() {
                    Some(Trigger::KeyboardSwap(_, desc)) => Some(desc.clone()),
                    _ => None,
                };

                return workspace.tiling_layer.next_focus(
                    direction,
                    seat,
                    focus_stack.iter(),
                    swap_desc,
                );
            }
            _ => None,
        })
        .cloned() else {
            return FocusResult::None;
        };

        if focused.handle_focus(seat, direction, None) {
            return FocusResult::Handled;
        }

        if workspace.is_tiled(&focused.active_window()) {
            if focused.is_maximized(false) {
                return FocusResult::None;
            }

            let focus_stack = workspace.focus_stack.get(seat);
            let swap_desc = match overview.active_trigger() {
                Some(Trigger::KeyboardSwap(_, desc)) => Some(desc.clone()),
                _ => None,
            };

            workspace
                .tiling_layer
                .next_focus(direction, seat, focus_stack.iter(), swap_desc)
        } else {
            let floating_layer = &set.workspaces[set.active].floating_layer;

            let geometry = sticky_layer
                .space
                .element_geometry(&focused)
                .or_else(|| floating_layer.space.element_geometry(&focused))
                .unwrap();

            let elements = sticky_layer
                .space
                .elements()
                .chain(floating_layer.space.elements())
                .filter(|elem| *elem != &focused)
                .map(|elem| {
                    (
                        elem,
                        sticky_layer
                            .space
                            .element_geometry(elem)
                            .or_else(|| floating_layer.space.element_geometry(elem))
                            .unwrap(),
                    )
                });

            let next = match direction {
                FocusDirection::Up => elements
                    .filter(|(_, other_geo)| other_geo.loc.y <= geometry.loc.y)
                    .min_by_key(|(_, other_geo)| {
                        let res = geometry.loc.y - other_geo.loc.y;
                        if res.is_positive() { res } else { i32::MAX }
                    }),
                FocusDirection::Down => elements
                    .filter(|(_, other_geo)| other_geo.loc.y > geometry.loc.y)
                    .max_by_key(|(_, other_geo)| {
                        let res = geometry.loc.y - other_geo.loc.y;
                        if res.is_negative() { res } else { i32::MIN }
                    }),
                FocusDirection::Left => elements
                    .filter(|(_, other_geo)| other_geo.loc.x <= geometry.loc.x)
                    .min_by_key(|(_, other_geo)| {
                        let res = geometry.loc.x - other_geo.loc.x;
                        if res.is_positive() { res } else { i32::MAX }
                    }),
                FocusDirection::Right => elements
                    .filter(|(_, other_geo)| other_geo.loc.x > geometry.loc.x)
                    .max_by_key(|(_, other_geo)| {
                        let res = geometry.loc.x - other_geo.loc.x;
                        if res.is_negative() { res } else { i32::MIN }
                    }),
                _ => return FocusResult::None,
            }
            .map(|(other, _)| other);

            next.map(|elem| FocusResult::Some(KeyboardFocusTarget::Element(elem.clone())))
                .unwrap_or(FocusResult::None)
        }
    }

    /// Cycle keyboard focus to the next/previous window of the active workspace,
    /// like a classic alt-tab. On the first Tab of a modifier hold the candidate order
    /// is snapshotted MRU-first and frozen (see [`Shell::alt_tab`], cleared when the base
    /// modifier releases). Each press then locates the currently focused window inside the
    /// frozen order and steps one over, so holding the modifier walks every window (in
    /// either direction) instead of toggling two, and closing a window mid-cycle can't
    /// desync a stored index.
    #[must_use]
    pub fn cycle_window(
        &mut self,
        forward: bool,
        seat: &Seat<State>,
    ) -> Option<KeyboardFocusTarget> {
        if self.alt_tab.is_none() {
            let output = seat.active_output();
            let set = self.workspaces.sets.get(&output)?;
            let workspace = &set.workspaces[set.active];

            // Most-recently-used order first (already skips dead/minimized)...
            let mut order: Vec<FocusTarget> =
                workspace.focus_stack.get(seat).iter().cloned().collect();
            // ...then any visible windows not yet focused this session, in layout order.
            for elem in set.sticky_layer.space.elements().chain(workspace.mapped()) {
                if !order
                    .iter()
                    .any(|t| matches!(t, FocusTarget::Window(m) if m == elem))
                {
                    order.push(FocusTarget::Window(elem.clone()));
                }
            }

            self.alt_tab = Some(order);
        }

        // Owned snapshot of the current keyboard focus (drops any keyboard borrow).
        let current = seat.get_keyboard().and_then(|k| k.current_focus());

        let order = self.alt_tab.as_mut()?;
        // Drop windows that closed mid-cycle; we re-locate the focus by identity below,
        // so shifting indices here can never desync the cycle.
        order.retain(|t| t.alive());
        // WMDE: one stop per window family, as in the switcher: a window whose modal dialog is
        // in the order is skipped, focusing it would land on the dialog. Grouped on every press,
        // so the window comes back once the dialog closes.
        let surface_of = |target: &FocusTarget| match target {
            FocusTarget::Window(mapped) => mapped.active_window(),
            FocusTarget::Fullscreen(surface) => surface.clone(),
        };
        let windows = order.iter().map(surface_of).collect::<Vec<_>>();
        // WMDE: a window with a parent in the order that stands for no one is reached through
        // its parent, as in the switcher (`switcher::collect`).
        let order =
            switcher::layout::modal_families(order.clone(), |t| switcher::dialog_of(self, t))
                .into_iter()
                .filter(|(t, behind)| {
                    !behind.is_empty()
                        || !windows
                            .iter()
                            .any(|parent| parent.is_parent_of(&surface_of(t)))
                })
                .map(|(t, _)| t)
                .collect::<Vec<_>>();
        let n = order.len();
        if n == 0 {
            self.alt_tab = None;
            return None;
        }

        // Find where the currently focused window sits in the frozen order.
        let current_idx = current.as_ref().and_then(|focus| match focus {
            KeyboardFocusTarget::Element(elem) => order
                .iter()
                .position(|t| matches!(t, FocusTarget::Window(m) if m == elem)),
            KeyboardFocusTarget::Fullscreen(surface) => order
                .iter()
                .position(|t| matches!(t, FocusTarget::Fullscreen(s) if s == surface)),
            _ => None,
        });
        // WMDE: a focused window left out of the order sits where its family does.
        let current_idx = current_idx.or_else(|| {
            let window = current.as_ref()?.active_window()?;
            order
                .iter()
                .position(|t| self.descendants_of(&surface_of(t)).contains(&window))
        });

        // Step one from the current window; if focus isn't a window in the snapshot
        // (e.g. a layer surface), land on the MRU top instead.
        let next = match current_idx {
            Some(i) if forward => (i + 1) % n,
            Some(i) => (i + n - 1) % n,
            None if forward => 0,
            None => n - 1,
        };

        Some(order[next].clone().into())
    }

    #[must_use]
    pub fn move_current_element(&mut self, direction: Direction, seat: &Seat<State>) -> MoveResult {
        let Some(output) = seat.focused_output() else {
            return MoveResult::None;
        };
        let workspace = self.active_space(&output).unwrap();
        let focus_stack = workspace.focus_stack.get(seat);
        match focus_stack.last().cloned() {
            Some(FocusTarget::Fullscreen(surface)) => {
                MoveResult::MoveFurther(KeyboardFocusTarget::Fullscreen(surface))
            }
            Some(FocusTarget::Window(mapped)) => {
                if let Some(set) = self
                    .workspaces
                    .sets
                    .values_mut()
                    .find(|set| set.sticky_layer.mapped().any(|m| &mapped == m))
                {
                    set.sticky_layer.move_current_element(
                        direction,
                        seat,
                        ManagedLayer::Sticky,
                        self.theme.clone(),
                    )
                } else {
                    let theme = self.theme.clone();
                    if mapped
                        .maximized_state
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|state| state.original_layer == ManagedLayer::Tiling)
                    {
                        self.unmaximize_request(&mapped, ModalBehavior::Ignore);
                    }

                    let workspace = self.active_space_mut(&output).unwrap();
                    workspace
                        .floating_layer
                        .move_current_element(direction, seat, ManagedLayer::Floating, theme)
                        .or_else(|| workspace.tiling_layer.move_current_node(direction, seat))
                }
            }
            _ => MoveResult::None,
        }
    }

    pub fn menu_resize_request(
        &mut self,
        mapped: &CosmicMapped,
        seat: &Seat<State>,
        edge: ResizeEdge,
        edge_snap_threshold: u32,
        modal: ModalBehavior,
    ) -> Option<(
        (
            Option<(PointerFocusTarget, Point<f64, Logical>)>,
            Point<i32, Global>,
        ),
        (ResizeGrab, Focus),
    )> {
        if mapped.is_fullscreen(true) || mapped.is_maximized(true) {
            return None;
        }

        let mut start_data = check_grab_preconditions(seat, None, None)?;
        if self.block_by_modal_child(&mapped.active_window(), modal) {
            return None;
        }

        let (floating_layer, geometry) = if let Some(set) = self
            .workspaces
            .sets
            .values_mut()
            .find(|set| set.sticky_layer.mapped().any(|m| m == mapped))
        {
            let geometry = set
                .sticky_layer
                .element_geometry(mapped)
                .unwrap()
                .to_global(&set.output);
            (&mut set.sticky_layer, geometry)
        } else {
            let workspace = self.space_for_mut(mapped)?;
            let geometry = workspace
                .element_geometry(mapped)
                .unwrap()
                .to_global(workspace.output());
            (&mut workspace.floating_layer, geometry)
        };

        let new_loc = if edge.contains(ResizeEdge::LEFT) {
            Point::<i32, Global>::from((geometry.loc.x, geometry.loc.y + (geometry.size.h / 2)))
        } else if edge.contains(ResizeEdge::RIGHT) {
            Point::<i32, Global>::from((
                geometry.loc.x + geometry.size.w,
                geometry.loc.y + (geometry.size.h / 2),
            ))
        } else if edge.contains(ResizeEdge::TOP) {
            Point::<i32, Global>::from((geometry.loc.x + (geometry.size.w / 2), geometry.loc.y))
        } else if edge.contains(ResizeEdge::BOTTOM) {
            Point::<i32, Global>::from((
                geometry.loc.x + (geometry.size.w / 2),
                geometry.loc.y + geometry.size.h,
            ))
        } else {
            return None;
        };

        let element_offset = (new_loc - geometry.loc).as_logical();
        let focus = mapped
            .focus_under(element_offset.to_f64(), WindowSurfaceType::ALL, seat)
            .map(|(target, surface_offset)| (target, (surface_offset + element_offset.to_f64())));
        start_data.set_location(new_loc.as_logical().to_f64());
        start_data.set_focus(focus.clone());

        let grab: ResizeGrab = if let Some(grab) = floating_layer.resize_request(
            mapped,
            seat,
            start_data.clone(),
            edge,
            edge_snap_threshold,
            ReleaseMode::Click,
        ) {
            grab.into()
        } else {
            let ws = self.space_for_mut(mapped)?;
            let node_id = mapped.tiling_node_id.lock().unwrap().clone()?;
            let (node, left_up_idx, orientation) = ws.tiling_layer.resize_request(node_id, edge)?;
            ResizeForkGrab::new(
                start_data,
                new_loc.to_f64(),
                node,
                left_up_idx,
                orientation,
                ws.output.downgrade(),
                ReleaseMode::Click,
            )
            .into()
        };

        Some(((focus, new_loc), (grab, Focus::Keep)))
    }

    pub fn maximize_toggle(
        &mut self,
        window: &CosmicMapped,
        seat: &Seat<State>,
        loop_handle: &LoopHandle<'static, State>,
        modal: ModalBehavior,
    ) {
        if self.block_by_modal_child(&window.active_window(), modal) {
            return;
        }
        if window.is_maximized(true) {
            self.unmaximize_request(window, ModalBehavior::Ignore);
        } else {
            if window.is_fullscreen(true) {
                return;
            }
            self.maximize_request(window, seat, true, loop_handle, ModalBehavior::Ignore);
        }
    }

    pub fn minimize_request<S>(&mut self, surface: &S, modal: ModalBehavior)
    where
        CosmicSurface: PartialEq<S>,
    {
        if self.block_by_modal_child(surface, modal) {
            return;
        }
        // WMDE: the windows with a parent go with it, as owned windows do in Windows.
        if let Some(window) = self.window_for(surface) {
            for child in self.descendants_of(&window) {
                self.minimize_window::<CosmicSurface>(&child, Some(&window));
            }
        }
        self.minimize_window(surface, None);
    }

    /// `button_of` is the window whose panel button the animation goes to, if not its own.
    fn minimize_window<S>(&mut self, surface: &S, button_of: Option<&CosmicSurface>)
    where
        CosmicSurface: PartialEq<S>,
    {
        if let Some((set, mapped)) = self.workspaces.sets.values_mut().find_map(|set| {
            let mapped = set
                .sticky_layer
                .mapped()
                .find(|m| &m.active_window() == surface)
                .cloned();
            mapped.map(|m| (set, m))
        }) {
            let to = minimize_rectangle(&set.output, button_of.unwrap_or(&mapped.active_window()));
            // WMDE: read the snap before `unmap` takes it, the way `Workspace::minimize` does,
            // so a snapped sticky window comes back into its cell when unminimized.
            let was_snapped = *mapped.floating_tiled.lock().unwrap();
            let geo = set.sticky_layer.unmap(&mapped, Some(to)).unwrap();
            set.minimized_windows.push(MinimizedWindow::Floating {
                window: mapped.clone(),
                previous: FloatingRestoreData {
                    geometry: geo,
                    output_size: set.output.geometry().size.as_logical(),
                    was_maximized: false,
                    was_snapped,
                },
            });
        } else if let Some((workspace, window)) =
            self.workspaces.sets.values_mut().find_map(|set| {
                set.workspaces.iter_mut().find_map(|workspace| {
                    let window = workspace
                        .get_fullscreen_surfaces()
                        .map(|f| f.surface.clone())
                        .chain(workspace.mapped().map(|m| m.active_window()))
                        .find(|s| s == surface);
                    window.map(|s| (workspace, s))
                })
            })
        {
            let to = minimize_rectangle(workspace.output(), button_of.unwrap_or(&window));
            if let Some(minimized) = workspace.minimize(surface, to) {
                workspace.minimized_windows.push(minimized);
            }
        }
    }

    pub fn unminimize_request<S>(
        &mut self,
        surface: &S,
        seat: &Seat<State>,
        loop_handle: &LoopHandle<'static, State>,
    ) where
        CosmicSurface: PartialEq<S>,
    {
        self.unminimize_window(surface, None, seat, loop_handle);
        // WMDE: the windows with a parent come back with it, also those minimized on their own:
        // they have no panel button to come back through.
        if let Some(window) = self.window_for(surface) {
            for child in self
                .descendants_of(&window)
                .into_iter()
                .filter(CosmicSurface::is_minimized)
            {
                self.unminimize_window::<CosmicSurface>(&child, Some(&window), seat, loop_handle);
            }
        }
    }

    /// `button_of` is the window whose panel button the animation starts from, if not its own.
    fn unminimize_window<S>(
        &mut self,
        surface: &S,
        button_of: Option<&CosmicSurface>,
        seat: &Seat<State>,
        loop_handle: &LoopHandle<'static, State>,
    ) where
        CosmicSurface: PartialEq<S>,
    {
        if let Some((set, window)) = self.workspaces.sets.values_mut().find_map(|set| {
            set.minimized_windows
                .iter()
                .position(|m| m.windows().any(|s| &s == surface))
                .map(|i| set.minimized_windows.swap_remove(i))
                .map(|window| (set, window))
        }) {
            let MinimizedWindow::Floating { window, previous } = window else {
                unreachable!("None sticky window in WorkspaceSet minimized_windows");
            };

            let from =
                minimize_rectangle(&set.output, button_of.unwrap_or(&window.active_window()));
            let previous_position =
                previous.position_relative(set.output.geometry().size.as_logical());
            if window.is_stack() {
                window.set_active(surface);
            }
            set.sticky_layer
                .remap_minimized(window.clone(), from, previous_position);
            // WMDE: `remap_minimized` places the window as a floating one, so the snap has to be
            // restated after it - the way `Workspace::unminimize` does for the non-sticky case.
            if let Some(corners) = previous.was_snapped {
                set.sticky_layer.restore_snap(&window, &corners);
            }
        } else {
            let Some((workspace, window)) = self.workspaces.spaces_mut().find_map(|w| {
                w.minimized_windows
                    .iter()
                    .position(|m| m.windows().any(|s| &s == surface))
                    .map(|i| w.minimized_windows.swap_remove(i))
                    .map(|window| (w, window))
            }) else {
                return;
            };

            if window.mapped().is_some_and(|m| m.is_stack()) {
                window.mapped().unwrap().set_active(surface);
            }
            let from = minimize_rectangle(
                workspace.output(),
                button_of.unwrap_or(&window.active_window()),
            );
            if let Some((surface, restore, _)) = workspace.unminimize(window, from, seat) {
                toplevel_leave_output(&surface, &workspace.output);
                toplevel_leave_workspace(&surface, &workspace.handle);
                self.remap_unfullscreened_window(surface, restore, loop_handle);
            }
        }
    }

    pub fn maximize_request(
        &mut self,
        mapped: &CosmicMapped,
        seat: &Seat<State>,
        animate: bool,
        loop_handle: &LoopHandle<'static, State>,
        modal: ModalBehavior,
    ) {
        if self.block_by_modal_child(&mapped.active_window(), modal) {
            return;
        }
        // WMDE: every way to maximize a window comes through here, except the keyboard moves,
        // see `FloatingLayout::move_element`.
        if mapped.has_fixed_size() {
            // An X11 window can open with the state already set by its client.
            if mapped.maximized_state.lock().unwrap().is_none() {
                mapped.set_maximized(false);
            }
            return;
        }
        self.unminimize_request(&mapped.active_window(), seat, loop_handle);

        let (original_layer, floating_layer, original_geometry) = if let Some(set) = self
            .workspaces
            .sets
            .values_mut()
            .find(|set| set.sticky_layer.mapped().any(|m| m == mapped))
        {
            let geometry = set.sticky_layer.element_geometry(mapped).unwrap();
            (ManagedLayer::Sticky, &mut set.sticky_layer, geometry)
        } else if let Some(workspace) = self.space_for_mut(mapped) {
            let layer = if workspace.is_tiled(&mapped.active_window()) {
                ManagedLayer::Tiling
            } else {
                ManagedLayer::Floating
            };
            let geometry = workspace.element_geometry(mapped).unwrap();
            (layer, &mut workspace.floating_layer, geometry)
        } else {
            return;
        };

        let mut state = mapped.maximized_state.lock().unwrap();
        if state.is_none() {
            *state = Some(MaximizedState {
                original_geometry,
                original_layer,
                original_snapped: None,
            });
            std::mem::drop(state);
            floating_layer.map_maximized(mapped.clone(), original_geometry, animate);
        }
    }

    pub fn unmaximize_request(
        &mut self,
        mapped: &CosmicMapped,
        modal: ModalBehavior,
    ) -> Option<Size<i32, Logical>> {
        if self.block_by_modal_child(&mapped.active_window(), modal) {
            return None;
        }
        if let Some(set) = self.workspaces.sets.values_mut().find(|set| {
            set.sticky_layer.mapped().any(|m| m == mapped)
                || set
                    .minimized_windows
                    .iter()
                    .any(|m| m.mapped().is_some_and(|m| m == mapped))
        }) {
            let mut state = mapped.maximized_state.lock().unwrap();
            if let Some(state) = state.take() {
                assert_eq!(state.original_layer, ManagedLayer::Sticky);

                if let Some(minimized) = set
                    .minimized_windows
                    .iter_mut()
                    .find(|m| m.mapped().is_some_and(|m| m == mapped))
                {
                    minimized.unmaximize(state.original_geometry, state.original_snapped);
                } else {
                    mapped.set_maximized(false);
                    set.sticky_layer.map_internal(
                        mapped.clone(),
                        Some(state.original_geometry.loc),
                        Some(state.original_geometry.size.as_logical()),
                        None,
                    );
                    // Re-apply the snap if the window was snapped when it was maximized.
                    if let Some(corners) = state.original_snapped {
                        // WMDE: `restore_snap`, not `snap_to_cell`: the pre-snap geometry is
                        // already recorded and must not be overwritten with the cell.
                        set.sticky_layer.restore_snap(mapped, &corners);
                    }
                }
                Some(state.original_geometry.size.as_logical())
            } else {
                None
            }
        } else if let Some(workspace) = self.space_for_mut(mapped) {
            workspace
                .unmaximize_request(mapped)
                .map(|geo| geo.size.as_logical())
        } else {
            None
        }
    }

    pub fn resize_request(
        &mut self,
        surface: &WlSurface,
        seat: &Seat<State>,
        serial: impl Into<Option<Serial>>,
        edges: ResizeEdge,
        edge_snap_threshold: u32,
        client_initiated: bool,
        modal: ModalBehavior,
    ) -> Option<(ResizeGrab, Focus)> {
        let serial = serial.into();
        let start_data =
            check_grab_preconditions(seat, serial, client_initiated.then_some(surface))?;
        if self.block_by_modal_child(surface, modal) {
            return None;
        }
        let mapped = self.element_for_surface(surface).cloned()?;
        if mapped.is_maximized(true) {
            return None;
        }

        // Reject duplicate resize requests (e.g. Steam sends two
        // _NET_WM_MOVERESIZE messages). Creating a new grab while one is
        // already active would corrupt the resize state when the old grab's
        // ungrab() overwrites the freshly-set Resizing state.
        if let Some(ResizeState::Resizing(data)) = *mapped.resize_state.lock().unwrap() {
            tracing::warn!(
                app_id = mapped.active_window().app_id(),
                active_edges = ?data.edges,
                requested_edges = ?edges,
                "Rejecting duplicate resize request while resize is already active",
            );
            return None;
        }

        let floating_layer = if let Some(set) = self
            .workspaces
            .sets
            .values_mut()
            .find(|set| set.sticky_layer.mapped().any(|m| m == &mapped))
        {
            &mut set.sticky_layer
        } else {
            let workspace = self.space_for_mut(&mapped)?;
            &mut workspace.floating_layer
        };

        let grab: ResizeGrab = if let Some(grab) = floating_layer.resize_request(
            &mapped,
            seat,
            start_data.clone(),
            edges,
            edge_snap_threshold,
            ReleaseMode::NoMouseButtons,
        ) {
            grab.into()
        } else {
            let ws = self.space_for_mut(&mapped)?;
            let node_id = mapped.tiling_node_id.lock().unwrap().clone()?;
            let (node, left_up_idx, orientation) =
                ws.tiling_layer.resize_request(node_id, edges)?;
            ResizeForkGrab::new(
                start_data,
                seat.get_pointer().unwrap().current_location().as_global(),
                node,
                left_up_idx,
                orientation,
                ws.output.downgrade(),
                ReleaseMode::NoMouseButtons,
            )
            .into()
        };

        Some((grab, Focus::Clear))
    }

    pub fn resize(&mut self, seat: &Seat<State>, direction: ResizeDirection, edge: ResizeEdge) {
        let Some(output) = seat.focused_output() else {
            return;
        };
        let (_, idx) = self.workspaces.active_num(&output);
        let Some(focused) = seat.get_keyboard().unwrap().current_focus() else {
            return;
        };
        let amount = (self
            .resize_state
            .take()
            .map(|(_, _, _, amount, _, _)| amount)
            .unwrap_or(10)
            + 2)
        .min(20);

        if self
            .workspaces
            .sets
            .get_mut(&output)
            .unwrap()
            .sticky_layer
            .resize(&focused, direction, edge, amount)
        {
            self.resize_state = Some((focused, direction, edge, amount, idx, output));
        } else if let Some(workspace) = self.workspaces.get_mut(idx, &output)
            && workspace.resize(&focused, direction, edge, amount)
        {
            self.resize_state = Some((focused, direction, edge, amount, idx, output));
        }
    }

    pub fn finish_resize(&mut self, direction: ResizeDirection, edge: ResizeEdge) {
        if let Some((old_focused, old_direction, old_edge, _, idx, output)) =
            self.resize_state.take()
            && old_direction == direction
            && old_edge == edge
        {
            let Some(toplevel) = old_focused.toplevel() else {
                return;
            };
            let Some(mapped) = self
                .workspaces
                .sets
                .values()
                .find_map(|set| {
                    set.sticky_layer
                        .mapped()
                        .find(|m| m.has_surface(&toplevel, WindowSurfaceType::TOPLEVEL))
                })
                .cloned()
                .or_else(|| {
                    let workspace = self.workspaces.get(idx, &output).unwrap();
                    workspace
                        .mapped()
                        .find(|m| m.has_surface(&toplevel, WindowSurfaceType::TOPLEVEL))
                        .cloned()
                })
            else {
                return;
            };

            let mut resize_state = mapped.resize_state.lock().unwrap();
            if let Some(ResizeState::Resizing(data)) = *resize_state {
                mapped.set_resizing(false);
                *resize_state = Some(ResizeState::WaitingForCommit(data));
            }
        }
    }

    #[must_use]
    pub fn toggle_stacking(
        &mut self,
        seat: &Seat<State>,
        window: &CosmicMapped,
    ) -> Option<KeyboardFocusTarget> {
        if !window.can_toggle_stacking() {
            return None;
        }

        if let Some(set) = self
            .workspaces
            .sets
            .values_mut()
            .find(|set| set.sticky_layer.mapped().any(|m| m == window))
        {
            let workspace = &mut set.workspaces[set.active];
            set.sticky_layer
                .toggle_stacking(window, workspace.focus_stack.get_mut(seat))
        } else if let Some(workspace) = self.space_for_mut(window) {
            if workspace.tiling_layer.mapped().any(|(m, _)| m == window) {
                workspace
                    .tiling_layer
                    .toggle_stacking(window, workspace.focus_stack.get_mut(seat))
            } else if workspace.floating_layer.mapped().any(|w| w == window) {
                workspace
                    .floating_layer
                    .toggle_stacking(window, workspace.focus_stack.get_mut(seat))
            } else {
                None
            }
        } else {
            None
        }
    }

    #[must_use]
    pub fn toggle_stacking_focused(
        &mut self,
        seat: &Seat<State>,
        loop_handle: &LoopHandle<'static, State>,
    ) -> Option<KeyboardFocusTarget> {
        let focused_output = seat.focused_output()?;
        let set = self.workspaces.sets.get_mut(&focused_output).unwrap();
        let workspace = &mut set.workspaces[set.active];

        if matches!(
            seat.get_keyboard().unwrap().current_focus(),
            Some(KeyboardFocusTarget::Fullscreen(_))
        ) {
            return None;
        }

        let maybe_window = workspace.focus_stack.get(seat).iter().next().cloned();
        if let Some(FocusTarget::Window(window)) = maybe_window {
            if !window.can_toggle_stacking() {
                return None;
            }

            let was_maximized = window.is_maximized(false);
            if was_maximized {
                workspace.unmaximize_request(&window);
            }

            let res = if set.sticky_layer.mapped().any(|m| m == &window) {
                set.sticky_layer
                    .toggle_stacking_focused(seat, workspace.focus_stack.get_mut(seat))
            } else if workspace.tiling_layer.mapped().any(|(m, _)| m == &window) {
                workspace
                    .tiling_layer
                    .toggle_stacking_focused(seat, workspace.focus_stack.get_mut(seat))
            } else if workspace.floating_layer.mapped().any(|w| w == &window) {
                workspace
                    .floating_layer
                    .toggle_stacking_focused(seat, workspace.focus_stack.get_mut(seat))
            } else {
                None
            };

            if was_maximized && let Some(KeyboardFocusTarget::Element(mapped)) = res.as_ref() {
                self.maximize_request(mapped, seat, false, loop_handle, ModalBehavior::Ignore);
            }

            res
        } else {
            None
        }
    }

    pub fn toggle_sticky(&mut self, seat: &Seat<State>, mapped: &CosmicMapped) {
        // clean from focus-stacks
        for workspace in self.workspaces.spaces_mut() {
            for seat in self.seats.iter() {
                let mut stack = workspace.focus_stack.get_mut(seat);
                stack.remove(mapped);
            }
        }

        if let Some(workspace) = self.space_for_mut(mapped) {
            let previous_layer = if workspace.is_tiled(&mapped.active_window()) {
                workspace.toggle_floating_window(seat, mapped);
                ManagedLayer::Tiling
            } else {
                ManagedLayer::Floating
            };
            let Some(geometry) = workspace.element_geometry(mapped) else {
                return;
            };
            workspace.unmap_element(mapped);

            *mapped.previous_layer.lock().unwrap() = Some(previous_layer);
            let output = workspace.output().clone();
            let handle = workspace.handle;

            for (window, _) in mapped.windows() {
                window.set_sticky(true);
                toplevel_leave_workspace(&window, &handle);
            }

            let set = self.workspaces.sets.get_mut(&output).unwrap();
            set.sticky_layer.map(mapped.clone(), geometry.loc);

            let mut state = mapped.maximized_state.lock().unwrap();
            if let Some(MaximizedState {
                original_geometry,
                original_layer: _,
                original_snapped,
            }) = *state
            {
                *state = Some(MaximizedState {
                    original_geometry,
                    original_layer: ManagedLayer::Sticky,
                    original_snapped,
                });
                std::mem::drop(state);
                set.workspaces[set.active].floating_layer.map_maximized(
                    mapped.clone(),
                    geometry,
                    false,
                );
            }
        } else if let Some(set) = self
            .workspaces
            .sets
            .values_mut()
            .find(|set| set.sticky_layer.mapped().any(|m| m == mapped))
        {
            let geometry = set.sticky_layer.unmap(mapped, None).unwrap();

            let workspace = &mut set.workspaces[set.active];
            for (window, _) in mapped.windows() {
                toplevel_enter_workspace(&window, &workspace.handle);
                window.set_sticky(false);
            }
            let previous_layer = mapped
                .previous_layer
                .lock()
                .unwrap()
                .take()
                .unwrap_or(ManagedLayer::Floating);

            match previous_layer {
                ManagedLayer::Tiling if workspace.tiling_enabled => {
                    let focus_stack = workspace.focus_stack.get(seat);
                    workspace
                        .tiling_layer
                        .map(mapped.clone(), Some(focus_stack.iter()), None);
                }
                ManagedLayer::Sticky => unreachable!(),
                _ => workspace.floating_layer.map(mapped.clone(), geometry.loc),
            }

            let mut state = mapped.maximized_state.lock().unwrap();
            if let Some(MaximizedState {
                original_geometry,
                original_layer: _,
                original_snapped,
            }) = *state
            {
                *state = Some(MaximizedState {
                    original_geometry,
                    original_layer: previous_layer,
                    original_snapped,
                });
                std::mem::drop(state);
                workspace
                    .floating_layer
                    .map_maximized(mapped.clone(), geometry, false);
            }
        }

        self.append_focus_stack(mapped.clone(), seat);
    }

    pub fn toggle_sticky_current(&mut self, seat: &Seat<State>) {
        if matches!(
            seat.get_keyboard().unwrap().current_focus(),
            Some(KeyboardFocusTarget::Fullscreen(_))
        ) {
            return;
        }
        let set = self.workspaces.sets.get_mut(&seat.active_output()).unwrap();
        let workspace = &mut set.workspaces[set.active];

        let maybe_window = workspace.focus_stack.get(seat).iter().next().cloned();
        if let Some(FocusTarget::Window(mapped)) = maybe_window {
            self.toggle_sticky(seat, &mapped);
        }
    }

    #[must_use]
    pub fn fullscreen_request<S>(
        &mut self,
        surface: &S,
        output: Output,
        _loop_handle: &LoopHandle<'static, State>,
        modal: ModalBehavior,
    ) -> Option<KeyboardFocusTarget>
    where
        CosmicSurface: PartialEq<S>,
    {
        if self.block_by_modal_child(surface, modal) {
            return None;
        }
        let mapped = self.element_for_surface(surface).cloned()?;
        let seat = self.seats.last_active().clone();
        let window;

        if let Some((old_output, set)) = self
            .workspaces
            .sets
            .iter_mut()
            .find(|(_, set)| set.sticky_layer.mapped().any(|m| m == &mapped))
        {
            let mut from = set.sticky_layer.element_geometry(&mapped).unwrap();
            let mut was_maximized = false;
            // WMDE: the cell this window is snapped to, so it can be restored to it.
            let mut was_snapped = None;
            let mut restore_state = None;
            let was_stack = mapped.is_stack();
            window = if let Some(stack) = mapped.stack_ref()
                && stack.len() > 1
            {
                let idx = stack.surfaces().position(|s| &s == surface)?;
                let surface = stack.remove_idx(idx)?;
                restore_state = Some(FullscreenRestoreState::Stack {
                    state: StackRestoreData {
                        stack: mapped.key(),
                        idx,
                    },
                });
                surface
            } else {
                // Must be set before `map_internal`/`unmap` below, as both may call
                // intermediate `configure()`, which would send a configure event without the
                // fullscreen state, causing clients like Chromium to cancel the transition.
                mapped.set_fullscreen(true);

                if let Some(state) = mapped.maximized_state.lock().unwrap().take() {
                    mapped.set_maximized(false);
                    set.sticky_layer.map_internal(
                        mapped.clone(),
                        Some(state.original_geometry.loc),
                        Some(state.original_geometry.size.as_logical()),
                        None,
                    );
                    // WMDE: `map_maximized` moved the snap marker off the window into
                    // `original_snapped`, so restate it here - the way `unmaximize_request` does
                    // for both the sticky and the non-sticky layer. That feeds the read below and
                    // lets `unmap` hand back the pre-snap size in `from`, which is what the
                    // restore path in `remap_unfullscreened_window` expects to find there.
                    if let Some(corners) = state.original_snapped {
                        set.sticky_layer.restore_snap(&mapped, &corners);
                    }
                    was_maximized = true;
                }

                // WMDE: read the snap before `unmap` takes it, so leaving fullscreen puts the
                // window back into its cell.
                was_snapped = *mapped.floating_tiled.lock().unwrap();
                from = set.sticky_layer.unmap(&mapped, None).unwrap();
                mapped.active_window()
            };

            toplevel_leave_output(&window, old_output);
            let old_output = old_output.downgrade();
            let workspace_handle = self.active_space(&output).unwrap().handle;
            toplevel_enter_output(&window, &output);
            toplevel_enter_workspace(&window, &workspace_handle);

            let workspace = self.active_space_mut(&output).unwrap();
            workspace.map_fullscreen(
                &window,
                &seat,
                Some(restore_state.unwrap_or(FullscreenRestoreState::Sticky {
                    output: old_output,
                    state: FloatingRestoreData {
                        geometry: from,
                        output_size: workspace.output.geometry().size.as_logical(),
                        was_maximized,
                        was_snapped,
                    },
                    was_stack,
                })),
                Some(from),
            );
        } else {
            let workspace = self.space_for_mut(&mapped)?;
            if mapped.is_minimized() {
                // TODO: Rewrite the `MinimizedWindow` to restore to fullscreen
                return None;
            }

            // Must be set before `unmap_surface()`.
            // `Workspace::unmap_surface` may call intermediate `configure()` internally, which would send
            // a configure event without the fullscreen state, causing clients like Chromium to cancel the transition.
            mapped.set_fullscreen(true);

            let from = workspace.element_geometry(&mapped).unwrap();
            let (surface, state) = workspace.unmap_surface(surface).unwrap();
            window = surface;
            let handle = workspace.handle;

            toplevel_leave_output(&window, &workspace.output);
            toplevel_leave_workspace(&window, &workspace.handle);

            let workspace = self.active_space_mut(&output).unwrap();
            toplevel_enter_output(&window, &output);
            toplevel_enter_workspace(&window, &workspace.handle);

            workspace.map_fullscreen(
                &window,
                &seat,
                match state {
                    WorkspaceRestoreData::Floating(floating_state) => {
                        Some(FullscreenRestoreState::Floating {
                            workspace: handle,
                            state: floating_state,
                            was_stack: mapped.is_stack(),
                        })
                    }
                    WorkspaceRestoreData::Tiling(tiling_state) => {
                        Some(FullscreenRestoreState::Tiling {
                            workspace: handle,
                            state: tiling_state,
                            was_stack: mapped.is_stack(),
                        })
                    }
                    WorkspaceRestoreData::Stack(stack_state) => {
                        Some(FullscreenRestoreState::Stack { state: stack_state })
                    }
                    WorkspaceRestoreData::Fullscreen(_) => unreachable!(),
                },
                Some(from),
            );
        };

        Some(KeyboardFocusTarget::Fullscreen(window))
    }

    pub fn unfullscreen_request<S>(
        &mut self,
        surface: &S,
        loop_handle: &LoopHandle<'static, State>,
        modal: ModalBehavior,
    ) -> Option<KeyboardFocusTarget>
    where
        CosmicSurface: PartialEq<S>,
    {
        if self.block_by_modal_child(surface, modal) {
            return None;
        }
        let maybe_workspace = self.workspaces.iter_mut().find_map(|(_, s)| {
            s.workspaces
                .iter_mut()
                .find(|w| w.get_fullscreen_surfaces().any(|f| &f.surface == surface))
        });

        if let Some(workspace) = maybe_workspace {
            let (old_fullscreen, restore, _) =
                workspace.remove_fullscreen_surface(surface).unwrap();
            toplevel_leave_output(&old_fullscreen, &workspace.output);
            toplevel_leave_workspace(&old_fullscreen, &workspace.handle);

            let window = self.remap_unfullscreened_window(old_fullscreen, restore, loop_handle);
            Some(KeyboardFocusTarget::Element(window))
        } else {
            None
        }
    }

    pub fn update_toolkit(
        &mut self,
        toolkit: cosmic::config::CosmicTk,
        xdg_activation_state: &XdgActivationState,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) {
        let mut container = cosmic::config::COSMIC_TK.write().unwrap();
        if *container != toolkit {
            *container = toolkit;
            drop(container);
            self.refresh(xdg_activation_state, workspace_state);
            self.workspaces.force_redraw();
        }
    }

    pub fn set_theme(
        &mut self,
        theme: cosmic::Theme,
        xdg_activation_state: &XdgActivationState,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) {
        self.theme = theme.clone();
        self.refresh(xdg_activation_state, workspace_state);
        self.workspaces.set_theme(theme.clone());
    }

    pub fn theme(&self) -> &cosmic::Theme {
        &self.theme
    }

    pub fn update_tiling_exceptions<'a, I>(&mut self, exceptions: I)
    where
        I: Iterator<Item = &'a ApplicationException>,
    {
        self.tiling_exceptions = layout::TilingExceptions::new(exceptions);
    }

    pub fn take_presentation_feedback(
        &self,
        output: &Output,
        render_element_states: &RenderElementStates,
    ) -> OutputPresentationFeedback {
        let mut output_presentation_feedback = OutputPresentationFeedback::new(output);

        if let Some(active) = self.active_space(output) {
            for fs in active.get_fullscreen_surfaces() {
                fs.surface.take_presentation_feedback(
                    &mut output_presentation_feedback,
                    surface_primary_scanout_output,
                    |surface, _| {
                        surface_presentation_feedback_flags_from_states(
                            surface,
                            None,
                            render_element_states,
                        )
                    },
                );
            }

            active.mapped().for_each(|mapped| {
                mapped.active_window().take_presentation_feedback(
                    &mut output_presentation_feedback,
                    surface_primary_scanout_output,
                    |surface, _| {
                        surface_presentation_feedback_flags_from_states(
                            surface,
                            None,
                            render_element_states,
                        )
                    },
                );
            });
        }

        self.override_redirect_windows.iter().for_each(|or| {
            if let Some(wl_surface) = or.wl_surface() {
                take_presentation_feedback_surface_tree(
                    &wl_surface,
                    &mut output_presentation_feedback,
                    surface_primary_scanout_output,
                    |surface, _| {
                        surface_presentation_feedback_flags_from_states(
                            surface,
                            None,
                            render_element_states,
                        )
                    },
                )
            }
        });

        let map = smithay::desktop::layer_map_for_output(output);
        for layer_surface in map.layers() {
            let namespace = self.workspaces.active_num(output).1;
            layer_surface.take_presentation_feedback(
                &mut output_presentation_feedback,
                surface_primary_scanout_output,
                |surface, _| {
                    surface_presentation_feedback_flags_from_states(
                        surface,
                        Some(namespace),
                        render_element_states,
                    )
                },
            );
        }

        output_presentation_feedback
    }

    pub fn mapped(&self) -> impl Iterator<Item = &CosmicMapped> {
        self.workspaces.iter().flat_map(|(_, set)| {
            set.sticky_layer
                .mapped()
                .chain(set.minimized_windows.iter().flat_map(|m| m.mapped()))
                .chain(set.workspaces.iter().flat_map(|w| {
                    w.mapped()
                        .chain(w.minimized_windows.iter().flat_map(|m| m.mapped()))
                }))
        })
    }
}

fn workspace_set_idx(
    state: &mut WorkspaceUpdateGuard<'_, State>,
    idx: u8,
    handle: &WorkspaceHandle,
    name: Option<&str>,
) {
    state.set_workspace_name(handle, name.unwrap_or(&format!("{}", idx)));
    state.set_workspace_coordinates(handle, &[idx as u32]);
}

pub fn check_grab_preconditions(
    seat: &Seat<State>,
    serial: Option<Serial>,
    client_initiated: Option<&WlSurface>,
) -> Option<GrabStartData> {
    use smithay::reexports::wayland_server::Resource;

    let pointer = seat.get_pointer().unwrap();
    let touch = seat.get_touch().unwrap();
    let tablet = seat.tablet_seat();
    let tools = tablet.get_tools();

    let start_data =
        if serial.is_some_and(|serial| touch.has_grab(serial)) {
            GrabStartData::Touch(touch.grab_start_data().unwrap())
        } else if let Some((desc, tool)) =
            serial.and_then(|serial| tools.iter().find(|(_, tool)| tool.has_grab(serial)))
        {
            GrabStartData::TabletTool {
                tool: desc.clone(),
                data: tool.grab_start_data().unwrap(),
            }
        } else {
            GrabStartData::Pointer(pointer.grab_start_data().unwrap_or_else(|| {
                PointerGrabStartData {
                    focus: pointer.current_focus().map(|f| (f, Point::from((0., 0.)))),
                    button: 0x110,
                    location: pointer.current_location(),
                }
            }))
        };

    if let Some(surface) = client_initiated {
        // Check that this surface has a click or touch down grab.
        if !match serial {
            Some(serial) => {
                pointer.has_grab(serial)
                    || touch.has_grab(serial)
                    || tools.values().any(|tool| tool.has_grab(serial))
            }
            None => {
                pointer.is_grabbed()
                    || touch.is_grabbed()
                    || tools.values().any(|tool| tool.is_grabbed())
            }
        } {
            return None;
        }

        // If the focus was for a different surface, ignore the request.
        if start_data.focus().is_none()
            || !start_data.focus().unwrap().0.same_client_as(&surface.id())
        {
            return None;
        }
    }

    Some(start_data)
}

/// WMDE: the span of global coordinates the pointer may occupy on `output`.
///
/// output_geometry.size is a rounded value and may undershoot/overshoot the accurate logical size
/// We constrain the position with:
/// - output_geometry.size so that we don't send leave events to a fullscreen app
/// - logical size so that the position doesn't end up outside the actual size of the output
/// See https://github.com/pop-os/cosmic-comp/pull/2568
///
/// Upstream computed this inline in the pointer motion arm and used it only for the clamp. It is
/// one function here because the edge remap needs the very same span three more times: for the
/// exit test, for the length it divides by and for the length it multiplies by. Two definitions
/// half a pixel apart would leave a sliver of the neighbour unreachable, which is the defect the
/// remap exists to remove.
fn pointer_rect(output: &Output) -> Rectangle<f64, Global> {
    let geometry = output.geometry();
    let scale = output.current_scale().fractional_scale();
    let physical = output
        .current_mode()
        .map(|mode| output.current_transform().transform_size(mode.size))
        .unwrap_or_default();
    let logical = physical.to_f64().to_logical(scale);
    Rectangle::new(
        geometry.loc.to_f64(),
        (
            logical.w.min(geometry.size.w as f64),
            logical.h.min(geometry.size.h as f64),
        )
            .into(),
    )
}

/// WMDE: the edges of `rect` that the motion `original -> position` leaves through, each with the
/// fraction of the motion at which that edge is reached, the edge reached first in front.
///
/// The raw end coordinate alone cannot say which edge a diagonal motion crossed; the fraction can.
fn edge_crossings(
    rect: Rectangle<f64, Global>,
    original: Point<f64, Global>,
    position: Point<f64, Global>,
) -> [Option<(Direction, f64)>; 2] {
    let fraction = |bound: f64, from: f64, delta: f64| {
        if delta == 0.0 {
            0.0
        } else {
            ((bound - from) / delta).clamp(0.0, 1.0)
        }
    };

    let horizontal = if position.x < rect.loc.x {
        Some((Direction::Left, rect.loc.x))
    } else if position.x >= rect.loc.x + rect.size.w {
        Some((Direction::Right, rect.loc.x + rect.size.w))
    } else {
        None
    }
    .map(|(direction, bound)| {
        (
            direction,
            fraction(bound, original.x, position.x - original.x),
        )
    });

    let vertical = if position.y < rect.loc.y {
        Some((Direction::Up, rect.loc.y))
    } else if position.y >= rect.loc.y + rect.size.h {
        Some((Direction::Down, rect.loc.y + rect.size.h))
    } else {
        None
    }
    .map(|(direction, bound)| {
        (
            direction,
            fraction(bound, original.y, position.y - original.y),
        )
    });

    match (horizontal, vertical) {
        (Some(h), Some(v)) if v.1 < h.1 => [Some(v), Some(h)],
        (horizontal, vertical) => [horizontal, vertical],
    }
}

/// WMDE: where `rect` starts and how far it reaches along the edge crossed in `direction`.
///
/// The shared edge runs along y for a left/right crossing, along x for an up/down one.
fn edge_span(rect: Rectangle<f64, Global>, direction: Direction) -> (f64, f64) {
    match direction {
        Direction::Left | Direction::Right => (rect.loc.y, rect.size.h),
        Direction::Up | Direction::Down => (rect.loc.x, rect.size.w),
    }
}

/// WMDE: the gap between the crossed edge of `from` and the facing edge of `to`, along the
/// crossing axis. Zero for touching outputs.
///
/// The wall is selected by this, not by `neighbor_outputs`' origin distance: for a Left or Up
/// crossing the origin distance equals the neighbour's own extent, so two stacked neighbours of
/// different width (height) whose facing edges align would rank differently and one of them
/// would drop out of the wall. `next_output` keeps the origin distance - that is upstream's
/// keyboard-focus semantics and stays untouched.
fn edge_gap(from: Rectangle<i32, Global>, to: Rectangle<i32, Global>, direction: Direction) -> i32 {
    match direction {
        Direction::Left => from.loc.x - (to.loc.x + to.size.w),
        Direction::Right => to.loc.x - (from.loc.x + from.size.w),
        Direction::Up => from.loc.y - (to.loc.y + to.size.h),
        Direction::Down => to.loc.y - (from.loc.y + from.size.h),
    }
}

/// WMDE: the span the outputs of a wall cover together along the edge crossed in `direction`.
///
/// A hole between two of them is spanned over: which one takes the position is decided afterwards,
/// by the position itself, and a hole in the wall is a hole in the desktop anyway.
fn wall_span(
    rects: impl Iterator<Item = Rectangle<f64, Global>>,
    direction: Direction,
) -> Option<(f64, f64)> {
    rects
        .fold(None, |wall: Option<(f64, f64)>, rect| {
            let (loc, len) = edge_span(rect, direction);
            Some(match wall {
                Some((start, end)) => (start.min(loc), end.max(loc + len)),
                None => (loc, loc + len),
            })
        })
        .map(|(start, end)| (start, end - start))
}

/// WMDE: move `position` onto the `(loc, len)` span `to`, keeping the fraction of the crossed edge
/// it left `from` at.
///
/// Perpendicular to the edge the coordinate is left alone, so the overshoot past the edge carries
/// into the neighbour. Along the edge only the crossing point is proportional; the part of the
/// motion that happens after the crossing is carried over unscaled, so one motion delivered as
/// several events lands where the same motion delivered as one event lands.
///
/// `None` for a degenerate edge (an output without a current mode): that is the only way a
/// division by zero, and with it a NaN position handed to clients, could get in.
fn remap_along_edge(
    from: Rectangle<f64, Global>,
    to: (f64, f64),
    direction: Direction,
    t: f64,
    original: Point<f64, Global>,
    mut position: Point<f64, Global>,
) -> Option<Point<f64, Global>> {
    let along_y = matches!(direction, Direction::Left | Direction::Right);
    let (from_loc, from_len) = edge_span(from, direction);
    let (to_loc, to_len) = to;
    if from_len <= 0.0 || to_len <= 0.0 {
        return None;
    }

    let (start, delta) = if along_y {
        (original.y, position.y - original.y)
    } else {
        (original.x, position.x - original.x)
    };
    // the clamp only bites when the motion left through the other axis first
    let exit = (start + t * delta).clamp(from_loc, from_loc + from_len);
    let along = to_loc + (exit - from_loc) / from_len * to_len + (1.0 - t) * delta;

    if along_y {
        position.y = along;
    } else {
        position.x = along;
    }
    Some(position)
}

// WMDE: tests for the pointer edge remap; upstream has no test module in this file.
#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, w: f64, h: f64) -> Rectangle<f64, Global> {
        Rectangle::new(Point::from((x, y)), Size::from((w, h)))
    }

    fn point(x: f64, y: f64) -> Point<f64, Global> {
        Point::from((x, y))
    }

    /// The span the outputs behind the crossed edge cover together, as `resolve_pointer_motion`
    /// hands it to `remap_along_edge`.
    fn wall<const N: usize>(
        rects: [Rectangle<f64, Global>; N],
        direction: Direction,
    ) -> (f64, f64) {
        wall_span(rects.into_iter(), direction).expect("wall")
    }

    /// The one crossing the remap must not disturb: two identical outputs side by side, where
    /// upstream's raw coordinate was already right.
    #[test]
    fn equal_rects_are_the_identity() {
        let a = rect(0.0, 0.0, 1920.0, 1080.0);
        let b = rect(1920.0, 0.0, 1920.0, 1080.0);
        for y in [0.0, 1.0, 540.0, 1079.0, 1079.5] {
            let original = point(1910.0, y);
            let position = point(1930.0, y);
            let (direction, t) = edge_crossings(a, original, position)[0].unwrap();
            assert_eq!(direction, Direction::Right);
            let remapped =
                remap_along_edge(a, wall([b], direction), direction, t, original, position)
                    .expect("remapped");
            assert!(
                (remapped.y - y).abs() <= f64::EPSILON * y.max(1.0),
                "y {y} came back as {}",
                remapped.y
            );
            assert_eq!(remapped.x, position.x, "perpendicular coordinate kept raw");
        }
    }

    /// The live pair. Every point of A's edge has to reach a point of B's, ends included, and
    /// coming back has to land where it started.
    #[test]
    fn full_edge_of_a_reaches_full_edge_of_b() {
        let a = rect(0.0, 0.0, 1920.0, 1080.0);
        let b = rect(1920.0, 0.0, 2560.0, 1600.0);

        let cross = |from, to, original: Point<f64, Global>, position| {
            let (direction, t) = edge_crossings(from, original, position)[0].unwrap();
            remap_along_edge(from, wall([to], direction), direction, t, original, position)
                .expect("remapped")
        };

        let top = cross(a, b, point(1910.0, 0.0), point(1930.0, 0.0));
        assert_eq!(top.y, 0.0);

        let bottom_y = 1080f64.next_down();
        let bottom = cross(a, b, point(1910.0, bottom_y), point(1930.0, bottom_y));
        // two ulps: one from A's own next_down, one from the division
        assert!(
            (bottom.y - 1600.0).abs() <= 2.0 * (1600f64.next_up() - 1600.0),
            "bottom of A reached {} instead of B's 1600",
            bottom.y
        );

        for y in [0.0, 17.0, 539.5, 1079.0] {
            let there = cross(a, b, point(1910.0, y), point(1930.0, y));
            let back = cross(b, a, point(1930.0, there.y), point(1910.0, there.y));
            assert!(
                (back.y - y).abs() < 1e-9,
                "round trip of {y} came back as {}",
                back.y
            );
        }
    }

    /// libinput may split one hand movement over several events. The landing point must not
    /// depend on where it splits it - that is what carrying the post-crossing part of the delta
    /// over unscaled buys.
    #[test]
    fn split_motion_lands_where_one_motion_lands() {
        let a = rect(0.0, 0.0, 1920.0, 1080.0);
        let b = rect(1920.0, 0.0, 2560.0, 1600.0);

        let cross = |original: Point<f64, Global>, position| {
            let (direction, t) = edge_crossings(a, original, position)[0].unwrap();
            remap_along_edge(a, wall([b], direction), direction, t, original, position)
                .expect("remapped")
        };

        let start = point(1900.0, 500.0);
        let end = point(1960.0, 560.0);
        let whole = cross(start, end);

        let middle = point(1910.0, 510.0);
        let halves = cross(middle, end);
        assert!(
            (whole.x - halves.x).abs() < 1e-9 && (whole.y - halves.y).abs() < 1e-9,
            "one event landed at {whole:?}, two events at {halves:?}"
        );
    }

    /// Two outputs stacked along the crossed edge are one wall. Their arrangement already covers
    /// the edge of the current output, so nothing may move - the pointer has to stay on the row
    /// it was on, and both of them have to stay reachable.
    #[test]
    fn stacked_neighbors_are_one_wall() {
        let a = rect(0.0, 0.0, 3840.0, 2160.0);
        let upper = rect(3840.0, 0.0, 1920.0, 1080.0);
        let lower = rect(3840.0, 1080.0, 1920.0, 1080.0);

        for y in [0.0, 540.0, 1079.0, 1080.0, 1600.0, 2159.0] {
            let original = point(3830.0, y);
            let position = point(3850.0, y);
            let (direction, t) = edge_crossings(a, original, position)[0].unwrap();
            let remapped = remap_along_edge(
                a,
                wall([upper, lower], direction),
                direction,
                t,
                original,
                position,
            )
            .expect("remapped");
            assert!(
                (remapped.y - y).abs() < 1e-9,
                "y {y} came back as {}",
                remapped.y
            );
        }
    }

    /// An output between modeset and hotplug has no mode and a zero-sized span. Dividing by it
    /// would hand clients a NaN position.
    #[test]
    fn degenerate_edge_is_refused() {
        let a = rect(0.0, 0.0, 1920.0, 1080.0);
        let degenerate = rect(1920.0, 0.0, 2560.0, 0.0);
        let original = point(1910.0, 500.0);
        let position = point(1930.0, 500.0);
        assert!(
            remap_along_edge(
                a,
                wall([degenerate], Direction::Right),
                Direction::Right,
                0.5,
                original,
                position
            )
            .is_none()
        );
        assert!(
            remap_along_edge(
                degenerate,
                wall([a], Direction::Left),
                Direction::Left,
                0.5,
                original,
                position
            )
            .is_none()
        );
        assert!(wall_span(std::iter::empty(), Direction::Right).is_none());

        // a motion with no component on the crossed axis must not divide by zero either
        let crossings = edge_crossings(a, point(1930.0, 500.0), point(1930.0, 500.0));
        assert_eq!(crossings[0], Some((Direction::Right, 0.0)));
    }

    /// A diagonal motion out of a corner crosses two edges; the one reached first decides
    /// which neighbour is tried first, so the ordering is load-bearing.
    #[test]
    fn corner_exit_orders_crossings_by_fraction() {
        let a = rect(0.0, 0.0, 1920.0, 1080.0);
        // bottom edge reached at t = (1080-1060)/80 = 0.25, right at t = (1920-1900)/40 = 0.5
        let crossings = edge_crossings(a, point(1900.0, 1060.0), point(1940.0, 1140.0));
        assert_eq!(crossings[0], Some((Direction::Down, 0.25)));
        assert_eq!(crossings[1], Some((Direction::Right, 0.5)));
    }

    /// An Up/Down crossing remaps along x; every other test crosses Left or Right, so this
    /// is the only coverage the vertical arms of edge_span and edge_crossings get.
    #[test]
    fn vertical_crossing_remaps_along_x() {
        let a = rect(0.0, 0.0, 1920.0, 1080.0);
        let b = rect(0.0, 1080.0, 2560.0, 1440.0);
        let original = point(960.0, 1070.0);
        let position = point(960.0, 1090.0);
        // a vertical-only crossing sits in the second slot; the caller reads through flatten
        let (direction, t) = edge_crossings(a, original, position)
            .into_iter()
            .flatten()
            .next()
            .unwrap();
        assert_eq!((direction, t), (Direction::Down, 0.5));
        let remapped = remap_along_edge(a, wall([b], direction), direction, t, original, position)
            .expect("remapped");
        // the middle of A's bottom edge is the middle of B's top edge
        assert!((remapped.x - 1280.0).abs() < 1e-9, "x = {}", remapped.x);
        assert_eq!(remapped.y, 1090.0, "perpendicular coordinate kept raw");
    }

    /// Wall membership is ranked by the gap between facing edges, not by origin distance:
    /// for a Left crossing the origin distance equals the neighbour's own width, so two
    /// stacked left neighbours of different width would rank differently despite their
    /// facing edges lining up.
    #[test]
    fn wall_membership_ignores_neighbor_extent() {
        let irect = |x: i32, y: i32, w: i32, h: i32| {
            Rectangle::<i32, Global>::new(Point::from((x, y)), Size::from((w, h)))
        };
        let current = irect(0, 0, 3840, 2160);
        let narrow = irect(-1920, 0, 1920, 1080);
        let wide = irect(-2560, 1080, 2560, 1080);
        assert_eq!(edge_gap(current, narrow, Direction::Left), 0);
        assert_eq!(edge_gap(current, wide, Direction::Left), 0);
        // above, below and to the right the same alignment also ranks as touching
        assert_eq!(edge_gap(current, irect(500, -600, 800, 600), Direction::Up), 0);
        assert_eq!(edge_gap(current, irect(500, 2160, 800, 600), Direction::Down), 0);
        assert_eq!(edge_gap(current, irect(3840, 0, 800, 600), Direction::Right), 0);
        // a detached neighbour reports its distance to the crossed edge
        assert_eq!(edge_gap(current, irect(3900, 0, 800, 600), Direction::Right), 60);
    }

    /// A hole between the outputs of a wall is spanned over, as the doc comment promises.
    #[test]
    fn wall_span_bridges_holes() {
        let upper = rect(3840.0, 0.0, 1920.0, 1080.0);
        let lower = rect(3840.0, 1200.0, 1920.0, 880.0);
        assert_eq!(
            wall_span([upper, lower].into_iter(), Direction::Right),
            Some((0.0, 2080.0))
        );
    }

    /// One relative motion `original -> original + delta` on a layout of bare rects, driven
    /// through the real helpers in the exact order `resolve_pointer_motion` composes them:
    /// `edge_crossings`, per-crossing neighbour lookup (`neighbor_outputs`' band filter and
    /// origin-distance test, wall membership ranked by `edge_gap`), `wall_span`,
    /// `remap_along_edge`, the output lookup, and upstream's clamp with `next_down`. Rect
    /// coordinates must be integral so that the `geometry()` stand-in is exact, as it is on
    /// the live layout at scale 100%.
    fn simulate(
        layout: &[Rectangle<f64, Global>],
        current: usize,
        original: Point<f64, Global>,
        delta: (f64, f64),
    ) -> (usize, Point<f64, Global>) {
        let as_i32 = |r: Rectangle<f64, Global>| {
            Rectangle::<i32, Global>::new(
                Point::from((r.loc.x as i32, r.loc.y as i32)),
                Size::from((r.size.w as i32, r.size.h as i32)),
            )
        };
        let current_rect = layout[current];
        assert!(
            current_rect.contains(original),
            "harness misuse: {original:?} is not on output {current}"
        );
        let mut position = original + Point::from(delta);

        // `neighbor_outputs`: not the current output, overlapping the band of the crossed
        // edge, origin strictly further along the crossing axis; paired with the origin
        // distance `next_output` ranks by
        let neighbors = |direction: Direction| {
            let cur = as_i32(current_rect);
            layout
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != current)
                .filter(|(_, r)| {
                    let geo = as_i32(**r);
                    match direction {
                        Direction::Left | Direction::Right => {
                            geo.loc.y < cur.loc.y + cur.size.h
                                && geo.loc.y + geo.size.h > cur.loc.y
                        }
                        Direction::Up | Direction::Down => {
                            geo.loc.x < cur.loc.x + cur.size.w
                                && geo.loc.x + geo.size.w > cur.loc.x
                        }
                    }
                })
                .filter_map(|(i, r)| {
                    let origin = as_i32(*r).loc;
                    let res = match direction {
                        Direction::Up => cur.loc.y - origin.y,
                        Direction::Down => origin.y - cur.loc.y,
                        Direction::Left => cur.loc.x - origin.x,
                        Direction::Right => origin.x - cur.loc.x,
                    };
                    (res > 0).then_some((i, res))
                })
                .collect::<Vec<_>>()
        };

        let remapped = edge_crossings(current_rect, original, position)
            .into_iter()
            .flatten()
            .filter(|_| !as_i32(current_rect).to_f64().contains(position))
            .find_map(|(direction, t)| {
                let candidates = neighbors(direction);
                let nearest = candidates
                    .iter()
                    .map(|(i, _)| edge_gap(as_i32(current_rect), as_i32(layout[*i]), direction))
                    .min()?;
                let wall = wall_span(
                    candidates
                        .iter()
                        .filter(|(i, _)| {
                            edge_gap(as_i32(current_rect), as_i32(layout[*i]), direction)
                                == nearest
                        })
                        .map(|(i, _)| layout[*i]),
                    direction,
                )?;
                let remapped =
                    remap_along_edge(current_rect, wall, direction, t, original, position)?;
                Some((direction, remapped))
            });

        let crossed = remapped.map(|(direction, remapped_position)| {
            position = remapped_position;
            direction
        });

        let output = match (
            layout
                .iter()
                .position(|r| as_i32(*r).to_f64().contains(position)),
            crossed,
        ) {
            (Some(i), _) => i,
            (None, Some(direction)) => neighbors(direction)
                .into_iter()
                .min_by_key(|(_, res)| *res)
                .map(|(i, _)| i)
                .unwrap_or(current),
            (None, None) => current,
        };

        let rect = layout[output];
        position.x = position
            .x
            .clamp(rect.loc.x, (rect.loc.x + rect.size.w).next_down());
        position.y = position
            .y
            .clamp(rect.loc.y, (rect.loc.y + rect.size.h).next_down());
        (output, position)
    }

    /// Property sweep on the live VM layout (1920x1080 at (0,0) next to 2560x1600 at
    /// (1920,0), both at scale 100%): the remap keeps the edge fraction on the way out,
    /// mirrored crossings come back to where they started, and alternating crossings do not
    /// walk the pointer along the edge. Any failure here is a real jump the design does not
    /// account for.
    #[test]
    fn crossing_never_ratchets() {
        let a = rect(0.0, 0.0, 1920.0, 1080.0);
        let b = rect(1920.0, 0.0, 2560.0, 1600.0);
        let layout = [a, b];

        // (a) crossing right keeps the edge fraction plus the unscaled residual, and stays
        // inside B's span; (b) the mirrored crossing back returns to the start
        for y in (0..1080).step_by(7) {
            let y = y as f64;
            for (dx, f) in [(1.0, 0.5), (3.0, 0.25), (17.0, 0.75), (120.0, 0.9)] {
                for dy in [-9.0, 0.0, 9.0] {
                    let original = point(1920.0 - dx * f, y);
                    let t = (1920.0 - original.x) / dx;
                    let (out, land) = simulate(&layout, 0, original, (dx, dy));
                    assert_eq!(out, 1, "y {y} dx {dx} dy {dy}: did not land on B");
                    assert!(
                        (0.0..1600.0).contains(&land.y),
                        "y {y} dx {dx} dy {dy}: landed outside B's span at {}",
                        land.y
                    );
                    assert_eq!(
                        land.x,
                        original.x + dx,
                        "y {y} dx {dx} dy {dy}: perpendicular overshoot not carried raw"
                    );
                    let exit = (y + t * dy).clamp(0.0, 1080.0);
                    let expected =
                        (exit / 1080.0 * 1600.0 + (1.0 - t) * dy).clamp(0.0, 1600f64.next_down());
                    assert!(
                        (land.y - expected).abs() < 1e-6,
                        "y {y} dx {dx} dy {dy}: landed at {} instead of {expected} \
                         (exit fraction {})",
                        land.y,
                        exit / 1080.0
                    );

                    let (back_out, ret) = simulate(&layout, 1, land, (-dx, -dy));
                    assert_eq!(back_out, 0, "y {y} dx {dx} dy {dy}: did not return to A");
                    // away from the ends the round trip is exact; where a clamp bit, the
                    // error is bounded by the two unscaled residuals
                    let bound = if dy == 0.0 { 1e-9 } else { 2.0 * dy.abs() + 1e-6 };
                    assert!(
                        (ret.y - y).abs() <= bound,
                        "y {y} dx {dx} dy {dy}: returned at {} - drift {:+e}",
                        ret.y,
                        ret.y - y
                    );
                }
            }
        }

        // (c) 200 alternating crossings at fixed physical y with zero dy: the pointer must
        // come back to the identical y every cycle - a drift here is a ratchet that walks
        // the cursor up or down the edge event by event
        for y0 in (0..1080).step_by(7) {
            let mut y = y0 as f64;
            let mut first_return = None;
            for cycle in 0..200 {
                let (out, land) = simulate(&layout, 0, point(1911.5, y), (17.0, 0.0));
                assert_eq!(out, 1, "y0 {y0} cycle {cycle}: did not land on B");
                assert!(
                    (0.0..1600.0).contains(&land.y),
                    "y0 {y0} cycle {cycle}: landed outside B's span at {}",
                    land.y
                );
                let (back, ret) = simulate(&layout, 1, land, (-17.0, 0.0));
                assert_eq!(back, 0, "y0 {y0} cycle {cycle}: did not return to A");
                y = ret.y;
                let first = *first_return.get_or_insert(y);
                assert!(
                    y == first && (y - y0 as f64).abs() <= 1e-9,
                    "y0 {y0} cycle {cycle}: came back at {y}, first cycle gave {first} - ratchet"
                );
            }
        }
    }

    // ------------------------------------------------------------------------------------
    // ARM-LEVEL SIMULATION of the full `resolve_pointer_motion` composition.
    //
    // `simulate` above drives the helpers; `resolve_sim` below replicates the production
    // control flow line by line (each block cites the mirrored lines) and the stream tests
    // chain events the way the input arm chains them: the next event's `original_position`
    // is the previous event's delivered position (input/mod.rs:326 reads
    // `ptr.current_location()`, which smithay's default grab stored from the position
    // delivered at input/mod.rs:597), and the next event's `current_output` is the previous
    // event's returned output (input/mod.rs:648 `seat.set_active_output(&output)`).
    // ------------------------------------------------------------------------------------

    /// `Output::geometry()` stand-in. On the live pair (scale 100%, mode == logical size)
    /// `pointer_rect` and `geometry()` are the same rectangle; the assert keeps the stand-in
    /// honest.
    fn geometry_sim(r: Rectangle<f64, Global>) -> Rectangle<i32, Global> {
        assert!(
            r.loc.x.fract() == 0.0
                && r.loc.y.fract() == 0.0
                && r.size.w.fract() == 0.0
                && r.size.h.fract() == 0.0,
            "harness misuse: layout rects must be integral, got {r:?}"
        );
        Rectangle::new(
            Point::from((r.loc.x as i32, r.loc.y as i32)),
            Size::from((r.size.w as i32, r.size.h as i32)),
        )
    }

    /// Mirrors `Shell::neighbor_outputs`, shell/mod.rs:2241-2273: not the current output
    /// (2249), overlapping the band of the crossed edge with strict inequalities
    /// (2250-2262), origin strictly further along the crossing axis, paired with the origin
    /// distance (2263-2272).
    fn neighbors_sim(
        layout: &[Rectangle<f64, Global>],
        current: usize,
        direction: Direction,
    ) -> Vec<(usize, i32)> {
        let cur = geometry_sim(layout[current]);
        layout
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != current)
            .filter(|(_, r)| {
                let geo = geometry_sim(**r);
                match direction {
                    Direction::Left | Direction::Right => {
                        geo.loc.y < cur.loc.y + cur.size.h && geo.loc.y + geo.size.h > cur.loc.y
                    }
                    Direction::Up | Direction::Down => {
                        geo.loc.x < cur.loc.x + cur.size.w && geo.loc.x + geo.size.w > cur.loc.x
                    }
                }
            })
            .filter_map(|(i, r)| {
                let origin = geometry_sim(*r).loc;
                let res = match direction {
                    Direction::Up => cur.loc.y - origin.y,
                    Direction::Down => origin.y - cur.loc.y,
                    Direction::Left => cur.loc.x - origin.x,
                    Direction::Right => origin.x - cur.loc.x,
                };
                (res > 0).then_some((i, res))
            })
            .collect()
    }

    /// Mirrors `Shell::resolve_pointer_motion`, shell/mod.rs:2320-2408, block by block.
    fn resolve_sim(
        layout: &[Rectangle<f64, Global>],
        current: usize,
        original: Point<f64, Global>,
        delta: (f64, f64),
        confined: bool,
        remap: bool,
    ) -> (usize, Point<f64, Global>) {
        // input/mod.rs:380-381: `original_position = position; position += event.delta()`
        let mut position = original + Point::from(delta);
        // shell/mod.rs:2328: `let current_rect = pointer_rect(current_output);`
        let current_rect = layout[current];

        // shell/mod.rs:2332-2334: the gate - `confined || !remap ||
        // !current_rect.contains(original_position)`
        let remapped = if confined || !remap || !current_rect.contains(original) {
            None
        } else {
            // shell/mod.rs:2335-2337: `edge_crossings(..).into_iter().flatten()`
            edge_crossings(current_rect, original, position)
                .into_iter()
                .flatten()
                // shell/mod.rs:2344: the veto - `geometry()`'s containment verdict wins
                .filter(|_| !geometry_sim(current_rect).to_f64().contains(position))
                .find_map(|(direction, t)| {
                    // shell/mod.rs:2346: `let current_geo = current_output.geometry();`
                    let current_geo = geometry_sim(current_rect);
                    // shell/mod.rs:2347-2350: nearest facing-edge gap, `?` bails to the
                    // next crossing when there is no neighbour that way
                    let nearest = neighbors_sim(layout, current, direction)
                        .into_iter()
                        .map(|(i, _)| edge_gap(current_geo, geometry_sim(layout[i]), direction))
                        .min()?;
                    // shell/mod.rs:2351-2358: the wall from the gap-filtered candidates
                    let wall = wall_span(
                        neighbors_sim(layout, current, direction)
                            .into_iter()
                            .filter(|(i, _)| {
                                edge_gap(current_geo, geometry_sim(layout[*i]), direction)
                                    == nearest
                            })
                            .map(|(i, _)| layout[i]),
                        direction,
                    )?;
                    // shell/mod.rs:2359-2366
                    let remapped =
                        remap_along_edge(current_rect, wall, direction, t, original, position)?;
                    Some((direction, remapped))
                })
        };

        // shell/mod.rs:2371-2374
        let crossed = remapped.map(|(direction, remapped_position)| {
            position = remapped_position;
            direction
        });

        // shell/mod.rs:2376-2389: lookup by containment, then the two fallbacks
        let output = match (
            layout
                .iter()
                .position(|r| geometry_sim(*r).to_f64().contains(position)),
            crossed,
        ) {
            (Some(i), _) => i,
            // shell/mod.rs:2384-2387 via `next_output` (shell/mod.rs:2228-2234): nearest
            // neighbour by origin distance; `min_by_key` keeps the first of equal ties,
            // matching `Iterator::min_by_key` over `self.outputs()` order
            (None, Some(direction)) => neighbors_sim(layout, current, direction)
                .into_iter()
                .min_by_key(|(_, res)| *res)
                .map(|(i, _)| i)
                .unwrap_or(current),
            (None, None) => current,
        };

        // shell/mod.rs:2396-2406: upstream's clamp with the half-open `next_down` bound
        let rect = layout[output];
        position.x = position
            .x
            .clamp(rect.loc.x, (rect.loc.x + rect.size.w).next_down());
        position.y = position
            .y
            .clamp(rect.loc.y, (rect.loc.y + rect.size.h).next_down());
        (output, position)
    }

    /// The live VM pair: A = Virtual-1 1920x1080 at (0,0), B = Virtual-2 2560x1600 at
    /// (1920,0), both at scale 100%.
    fn live_layout() -> [Rectangle<f64, Global>; 2] {
        [
            rect(0.0, 0.0, 1920.0, 1080.0),
            rect(1920.0, 0.0, 2560.0, 1600.0),
        ]
    }

    /// Whether a delivered position sits on a clamp bound of its output - the only way a
    /// clamp can have altered it, so split-equivalence checks skip these.
    fn on_bound(output: usize, p: Point<f64, Global>) -> bool {
        let r = live_layout()[output];
        p.x == r.loc.x
            || p.x == (r.loc.x + r.size.w).next_down()
            || p.y == r.loc.y
            || p.y == (r.loc.y + r.size.h).next_down()
    }

    struct Margins {
        crossings: usize,
        min_dev: f64,
        max_dev: f64,
    }

    impl Margins {
        fn new() -> Self {
            Self {
                crossings: 0,
                min_dev: f64::INFINITY,
                max_dev: f64::NEG_INFINITY,
            }
        }
        fn report(&self, label: &str) {
            println!(
                "{label}: {} crossings, dev(landing_y - closed_form) in [{:+e}, {:+e}]",
                self.crossings, self.min_dev, self.max_dev
            );
        }
    }

    /// The closed-form oracle and the invariant. For an A<->B transition the landing must
    /// never be ABOVE (smaller y than) `clamp(exit * ratio + (1 - t) * dy, target span)`;
    /// a same-output event must be exactly upstream's raw clamp - anything else is a
    /// phantom remap. Effective deltas are `(original + delta) - original`, the exact
    /// segment the production code sees after input/mod.rs:381.
    fn check_event(
        label: &str,
        current: usize,
        original: Point<f64, Global>,
        delta: (f64, f64),
        out: usize,
        land: Point<f64, Global>,
        m: &mut Margins,
    ) {
        let layout = live_layout();
        let (dx, dy) = delta;
        let px = original.x + dx;
        let py = original.y + dy;
        if out == current {
            let r = layout[current];
            let ex = px.clamp(r.loc.x, (r.loc.x + r.size.w).next_down());
            let ey = py.clamp(r.loc.y, (r.loc.y + r.size.h).next_down());
            assert!(
                land.x == ex && land.y == ey,
                "{label}: phantom remap without a transition: original {original:?} delta \
                 ({dx},{dy}) on output {current} delivered {land:?}, upstream clamp gives \
                 ({ex},{ey})"
            );
            return;
        }
        m.crossings += 1;
        let (from_h, to_h) = if current == 1 {
            (1600.0, 1080.0)
        } else {
            (1080.0, 1600.0)
        };
        let edx = px - original.x;
        let edy = py - original.y;
        let t = if edx == 0.0 {
            0.0
        } else {
            ((1920.0 - original.x) / edx).clamp(0.0, 1.0)
        };
        let exit = (original.y + t * edy).clamp(0.0, from_h);
        let predicted = (exit / from_h * to_h + (1.0 - t) * edy).clamp(0.0, to_h.next_down());
        let dev = land.y - predicted;
        m.min_dev = m.min_dev.min(dev);
        m.max_dev = m.max_dev.max(dev);
        assert!(
            dev >= -1e-9,
            "CRITICAL {label}: crossing {current}->{out} landed ABOVE the closed form: \
             original {original:?} delta ({dx},{dy}) t {t} exit {exit} predicted y \
             {predicted} landed {land:?}, dev {dev:+e}"
        );
        assert!(
            dev <= 1e-6,
            "{label}: crossing {current}->{out} landed below the closed form: original \
             {original:?} delta ({dx},{dy}) t {t} exit {exit} predicted y {predicted} \
             landed {land:?}, dev {dev:+e}"
        );
        let tr = layout[out];
        let ex = px.clamp(tr.loc.x, (tr.loc.x + tr.size.w).next_down());
        assert!(
            (land.x - ex).abs() <= 1e-9,
            "{label}: crossing {current}->{out} x not carried raw: original {original:?} \
             delta ({dx},{dy}) landed x {} expected {ex}",
            land.x
        );
    }

    /// Deliver `delta` from `original` in `k` equal chained steps - the same straight path
    /// a slow retrace takes - checking every event's invariant. Reports whether any
    /// delivered point sat on a clamp bound (then split-equivalence does not apply).
    fn chain_split(
        layout: &[Rectangle<f64, Global>; 2],
        start_out: usize,
        original: Point<f64, Global>,
        delta: (f64, f64),
        k: usize,
        m: &mut Margins,
    ) -> (usize, Point<f64, Global>, bool) {
        let (dx, dy) = delta;
        let step = (dx / k as f64, dy / k as f64);
        let mut cur = start_out;
        let mut pos = original;
        let mut touched = false;
        for _ in 0..k {
            let (out, land) = resolve_sim(layout, cur, pos, step, false, true);
            check_event("split step", cur, pos, step, out, land, m);
            touched |= on_bound(out, land);
            cur = out;
            pos = land;
        }
        (cur, pos, touched)
    }

    /// Deterministic xorshift64 - the streams must be reproducible in a failure report.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn unit(&mut self) -> f64 {
            (self.next() >> 11) as f64 / (1u64 << 53) as f64
        }
        fn range(&mut self, lo: f64, hi: f64) -> f64 {
            lo + self.unit() * (hi - lo)
        }
    }

    /// The three gate arms of shell/mod.rs:2332: `confined`, `!remap`, and a stale
    /// `original_position` off the current output all skip the remap and leave upstream's
    /// lookup and clamp - including the invisible-wall pin the remap exists to remove.
    #[test]
    fn arm_sim_gate_paths() {
        let layout = live_layout();
        let original = point(1930.0, 1300.0);
        // confined: raw (1910, 1300) is inside no output, current keeps it, clamp pins it
        let (out, land) = resolve_sim(&layout, 1, original, (-20.0, 0.0), true, true);
        assert_eq!((out, land), (1, point(1920.0, 1300.0)));
        // remap off: same wall
        let (out, land) = resolve_sim(&layout, 1, original, (-20.0, 0.0), false, false);
        assert_eq!((out, land), (1, point(1920.0, 1300.0)));
        // stale original on A while current says B: gate skips, raw lookup takes over
        let (out, land) = resolve_sim(&layout, 1, point(500.0, 500.0), (-20.0, 0.0), false, true);
        assert_eq!((out, land), (0, point(480.0, 500.0)));
    }

    /// Flick arcs: one accelerated libinput event carries the whole crossing with a curved
    /// tail - dx up to 600 with dy up to 0.3|dx| either way. Every crossing must land on
    /// the closed form, and the same path retraced in 2, 5 and 17 equal steps must land
    /// where the one event lands whenever no intermediate clamp bit.
    #[test]
    fn arm_sim_flick_arcs() {
        let layout = live_layout();
        let mut m = Margins::new();
        let mut split_checks = 0usize;
        let cases: [(usize, &[f64], f64); 2] = [
            (
                1,
                &[1920.0, 1921.0, 1925.0, 1950.0, 2050.0, 2200.0, 2519.0],
                -1.0,
            ),
            (
                0,
                &[1920f64.next_down(), 1915.0, 1890.0, 1790.0, 1620.0, 1321.0],
                1.0,
            ),
        ];
        for (cur, xs, sign) in cases {
            let from_h: f64 = if cur == 1 { 1600.0 } else { 1080.0 };
            let mut ys: Vec<f64> = (0..from_h as i32).step_by(97).map(|y| y as f64).collect();
            ys.extend([from_h - 1.0, from_h.next_down()]);
            for &x in xs {
                for &y in &ys {
                    for mag in [40.0, 70.0, 120.0, 200.0, 350.0, 600.0] {
                        let dx = sign * mag;
                        for c in [-0.3, -0.15, -0.05, 0.0, 0.05, 0.15, 0.3] {
                            let dy = c * mag;
                            let original = point(x, y);
                            let (out, land) =
                                resolve_sim(&layout, cur, original, (dx, dy), false, true);
                            check_event("flick", cur, original, (dx, dy), out, land, &mut m);
                            let one_touched = on_bound(out, land);
                            for k in [2usize, 5, 17] {
                                let (sout, sland, touched) =
                                    chain_split(&layout, cur, original, (dx, dy), k, &mut m);
                                if !touched && !one_touched {
                                    assert!(
                                        sout == out
                                            && (sland.y - land.y).abs() <= 1e-6
                                            && (sland.x - land.x).abs() <= 1e-6,
                                        "flick split k={k}: one event ({dx},{dy}) from \
                                         {original:?} on {cur} lands {land:?} on {out}, \
                                         {k} steps land {sland:?} on {sout}"
                                    );
                                    split_checks += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        m.report("flick arcs");
        println!("flick arcs: {split_checks} clamp-free split equivalences held");
        assert!(
            m.crossings > 1000,
            "stream too weak: {} crossings",
            m.crossings
        );
    }

    /// Micro-jitter: 250k random +-3 px events straddling x=1920 at heights 200..1580,
    /// chained exactly as the arm chains them (the walk crosses on ~9% of events, so the
    /// strength floor of 10k+ crossings needs the longer stream). The asymmetric pair
    /// (x1.481 up against x0.675 down) must not let noise land any single crossing above
    /// the closed form.
    #[test]
    fn arm_sim_micro_jitter() {
        let layout = live_layout();
        let mut rng = Rng(0x9E3779B97F4A7C15);
        let mut m = Margins::new();
        let mut cur = 1usize;
        let mut pos = point(1921.0, 800.0);
        for i in 0..250_000 {
            // keep the walk straddling the seam; a reseed is a fresh delivered state
            if pos.x < 1905.0 || pos.x > 1935.0 || i % 997 == 0 {
                if rng.unit() < 0.5 {
                    cur = 1;
                    pos = point(1920.0 + rng.range(0.0, 3.0), rng.range(200.0, 1580.0));
                } else {
                    cur = 0;
                    pos = point(1920.0 - rng.range(1e-6, 3.0), rng.range(200.0, 1079.0));
                }
            }
            let delta = (rng.range(-3.0, 3.0), rng.range(-3.0, 3.0));
            let (out, land) = resolve_sim(&layout, cur, pos, delta, false, true);
            check_event("jitter", cur, pos, delta, out, land, &mut m);
            cur = out;
            pos = land;
        }
        m.report("micro jitter");
        assert!(
            m.crossings > 10_000,
            "stream too weak: {} crossings",
            m.crossings
        );
    }

    /// Starts pinned exactly on the boundary (x = 1920.0 is B's own clamp lower bound and
    /// reachable) and in the corners, with zero-delta pauses before and after each event -
    /// a pause must be the identity, and the corner fall-through (a vertical crossing first
    /// by fraction, with no neighbour that way) must still land on the closed form of the
    /// horizontal crossing.
    #[test]
    fn arm_sim_boundary_and_corner_starts() {
        let layout = live_layout();
        let mut m = Margins::new();
        let a_right = 1920f64.next_down();
        let a_bottom = 1080f64.next_down();
        let b_bottom = 1600f64.next_down();
        let starts: &[(usize, Point<f64, Global>)] = &[
            (1, point(1920.0, 0.0)),
            (1, point(1920.0, 1e-12)),
            (1, point(1920.0, 1.0)),
            (1, point(1920.0, 200.0)),
            (1, point(1920.0, 800.0)),
            (1, point(1920.0, 1599.0)),
            (1, point(1920.0, b_bottom)),
            (0, point(a_right, 0.0)),
            (0, point(a_right, 1.0)),
            (0, point(a_right, 539.5)),
            (0, point(a_right, 1079.0)),
            (0, point(a_right, a_bottom)),
            (0, point(0.0, 0.0)),
            (0, point(0.0, a_bottom)),
        ];
        let dxs = [
            -600.0, -120.0, -17.0, -3.0, -1.0, -1e-9, -0.0, 0.0, 1e-9, 1.0, 3.0, 17.0, 120.0, 600.0,
        ];
        let dys = [
            -1600.0, -600.0, -120.0, -17.0, -1.0, -1e-9, 0.0, 1e-9, 1.0, 17.0, 120.0, 600.0, 1600.0,
        ];
        for &(cur, start) in starts {
            for dx in dxs {
                for dy in dys {
                    let (pout, ppos) = resolve_sim(&layout, cur, start, (0.0, 0.0), false, true);
                    assert!(
                        pout == cur && ppos == start,
                        "pause moved the pointer: {start:?} on {cur} -> {ppos:?} on {pout}"
                    );
                    let (out, land) = resolve_sim(&layout, cur, start, (dx, dy), false, true);
                    check_event("corner", cur, start, (dx, dy), out, land, &mut m);
                    let (pout, ppos) = resolve_sim(&layout, out, land, (0.0, 0.0), false, true);
                    assert!(
                        pout == out && ppos == land,
                        "trailing pause moved the pointer: {land:?} on {out} -> {ppos:?} on \
                         {pout}"
                    );
                }
            }
        }
        m.report("boundary and corner starts");
        assert!(
            m.crossings > 100,
            "stream too weak: {} crossings",
            m.crossings
        );
    }

    /// Every crossing split into two events at fractions around and exactly at the
    /// boundary hit, including a first event ending at x = 1920.0 sharp. Clamp-free splits
    /// must land where the one event lands; every event still holds the invariant.
    #[test]
    fn arm_sim_two_event_splits() {
        let layout = live_layout();
        let mut m = Margins::new();
        let mut split_checks = 0usize;
        let cases: [(usize, f64, f64); 2] = [(1, 1950.0, -1.0), (0, 1890.0, 1.0)];
        for (cur, x, sign) in cases {
            let from_h: f64 = if cur == 1 { 1600.0 } else { 1080.0 };
            for y in [1.0, 200.0, 539.5, 799.0, from_h - 2.0] {
                if y >= from_h {
                    continue;
                }
                for mag in [40.0, 60.0, 120.0, 350.0] {
                    let dx = sign * mag;
                    for dy in [-30.0, -6.0, 0.0, 6.0, 30.0] {
                        let original = point(x, y);
                        let (out, land) =
                            resolve_sim(&layout, cur, original, (dx, dy), false, true);
                        check_event("2ev whole", cur, original, (dx, dy), out, land, &mut m);
                        let one_touched = on_bound(out, land);
                        let t = ((1920.0 - x) / dx).clamp(0.0, 1.0);
                        let splits = [
                            0.05,
                            0.25,
                            0.5,
                            0.75,
                            0.95,
                            t,
                            t * 0.999,
                            t + (1.0 - t) * 0.001,
                        ];
                        for s in splits {
                            if !(s > 0.0 && s < 1.0) {
                                continue;
                            }
                            // the hand's deltas: libinput reports motion, not positions,
                            // so the second event carries the remaining (1-s) of the throw
                            // no matter where the first delivery landed
                            let d1 = (s * dx, s * dy);
                            let (o1, p1) = resolve_sim(&layout, cur, original, d1, false, true);
                            check_event("2ev first", cur, original, d1, o1, p1, &mut m);
                            let d2 = ((1.0 - s) * dx, (1.0 - s) * dy);
                            let (o2, p2) = resolve_sim(&layout, o1, p1, d2, false, true);
                            check_event("2ev second", o1, p1, d2, o2, p2, &mut m);
                            if !one_touched && !on_bound(o1, p1) && !on_bound(o2, p2) {
                                assert!(
                                    o2 == out
                                        && (p2.y - land.y).abs() <= 1e-6
                                        && (p2.x - land.x).abs() <= 1e-6,
                                    "two-event split s={s}: ({dx},{dy}) from {original:?} \
                                     on {cur} lands {land:?} on {out}, split lands {p2:?} \
                                     on {o2}"
                                );
                                split_checks += 1;
                            }
                        }
                    }
                }
            }
        }
        m.report("two-event splits");
        println!("two-event splits: {split_checks} clamp-free equivalences held");
        assert!(
            m.crossings > 500,
            "stream too weak: {} crossings",
            m.crossings
        );
    }

    /// input/mod.rs:403-413: with a resize grab the arm returns before `ptr.motion()`
    /// whenever the output changed, so the stored location and the active output both
    /// stay and the next event re-derives the crossing from the old point. Swallowing
    /// crossings at random must not open a way above the closed form.
    #[test]
    fn arm_sim_swallowed_crossings() {
        let layout = live_layout();
        let mut rng = Rng(0xD1B54A32D192ED03);
        let mut m = Margins::new();
        let mut cur = 1usize;
        let mut pos = point(1923.0, 700.0);
        for i in 0..20_000 {
            if pos.x < 1900.0 || pos.x > 1940.0 || i % 499 == 0 {
                if rng.unit() < 0.5 {
                    cur = 1;
                    pos = point(1920.0 + rng.range(0.0, 5.0), rng.range(200.0, 1580.0));
                } else {
                    cur = 0;
                    pos = point(1920.0 - rng.range(1e-6, 5.0), rng.range(200.0, 1079.0));
                }
            }
            let delta = (rng.range(-8.0, 8.0), rng.range(-8.0, 8.0));
            let (out, land) = resolve_sim(&layout, cur, pos, delta, false, true);
            check_event("swallow", cur, pos, delta, out, land, &mut m);
            if out != cur && rng.unit() < 0.5 {
                // swallowed: the arm returned before motion(), state stays
                continue;
            }
            cur = out;
            pos = land;
        }
        m.report("swallowed crossings");
        assert!(
            m.crossings > 1000,
            "stream too weak: {} crossings",
            m.crossings
        );
    }
}
