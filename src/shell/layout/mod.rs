// SPDX-License-Identifier: GPL-3.0-only

use cosmic_settings_config::{shortcuts::action::Orientation, window_rules::ApplicationException};
use regex::{Regex, RegexSet};
use smithay::{
    desktop::WindowSurface,
    utils::{Logical, Size},
    wayland::{
        compositor::with_states,
        shell::xdg::{XdgToplevelSurfaceData, dialog::ToplevelDialogHint},
    },
    xwayland::xwm::WmWindowType,
};
use tracing::warn;

use super::CosmicSurface;

pub mod floating;
pub mod tiling;

pub fn is_dialog(window: &CosmicSurface) -> bool {
    // Check "window type"
    match window.0.underlying_surface() {
        WindowSurface::Wayland(toplevel) => {
            if with_states(toplevel.wl_surface(), |states| {
                let attrs = states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .unwrap()
                    .lock()
                    .unwrap();
                attrs.parent.is_some() || attrs.dialog_hint == ToplevelDialogHint::Modal
            }) {
                return true;
            }
        }
        WindowSurface::X11(surface) => {
            if surface.is_override_redirect()
                || surface.is_modal()
                || !matches!(
                    surface.window_type(),
                    None | Some(WmWindowType::Normal) | Some(WmWindowType::Utility)
                )
            {
                return true;
            }
        }
    };

    // Check if sizing suggest dialog
    let max_size = window.max_size_without_ssd();
    let min_size = window.min_size_without_ssd();

    min_size.is_some() && min_size == max_size
}

/// WMDE: whether the client allows `window` one size only: its minimum and maximum are set and
/// equal on both axes. Such a window is never maximized, snapped or tiled, all of which would
/// give it another size.
///
/// Narrower than [`is_dialog`], which is also true for a window with a parent, and that one can
/// be resizable.
pub fn has_fixed_size(window: &CosmicSurface) -> bool {
    is_one_size(window.min_size_without_ssd(), window.max_size_without_ssd())
}

/// A zero is an axis without a limit, so two equal sizes with a zero in them fix one axis only.
fn is_one_size(min: Option<Size<i32, Logical>>, max: Option<Size<i32, Logical>>) -> bool {
    min == max && min.is_some_and(|size| size.w > 0 && size.h > 0)
}

/// WMDE: whether stacking can be toggled. The tab bar takes its height out of the window, so one
/// of one size does not become a stack; a stack is always free to come apart.
pub fn can_toggle_stacking(is_stack: bool, fixed_size: bool) -> bool {
    is_stack || !fixed_size
}

#[derive(Debug, Clone, Default)]
pub struct TilingExceptions {
    app_ids: RegexSet,
    titles: RegexSet,
}

impl TilingExceptions {
    pub fn new<'a, I>(exceptions_config: I) -> Self
    where
        I: Iterator<Item = &'a ApplicationException>,
    {
        let mut app_ids = Vec::new();
        let mut titles = Vec::new();

        for exception in exceptions_config {
            if let Err(e) = Regex::new(&exception.appid) {
                warn!("Invalid regex for appid: {}, {}", exception.appid, e);
                continue;
            }
            if let Err(e) = Regex::new(&exception.title) {
                warn!("Invalid regex for title: {}, {}", exception.appid, e);
                continue;
            }

            app_ids.push(exception.appid.clone());
            titles.push(exception.title.clone());
        }

        Self {
            app_ids: RegexSet::new(app_ids).unwrap(),
            titles: RegexSet::new(titles).unwrap(),
        }
    }
}

pub fn has_floating_exception(exceptions: &TilingExceptions, window: &CosmicSurface) -> bool {
    // else take a look at our exceptions
    let appid_matches = exceptions.app_ids.matches(&window.app_id());
    let title_matches = exceptions.titles.matches(&window.title());
    for idx in appid_matches.into_iter() {
        if title_matches.matched(idx) {
            return true;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(w: i32, h: i32) -> Option<Size<i32, Logical>> {
        Some((w, h).into())
    }

    #[test]
    fn equal_limits_on_both_axes_are_one_size() {
        assert!(is_one_size(size(320, 500), size(320, 500)));
    }

    #[test]
    fn a_window_free_on_an_axis_is_not_one_size() {
        // Equal on one axis, different on the other.
        assert!(!is_one_size(size(320, 500), size(320, 900)));
        assert!(!is_one_size(size(320, 500), size(640, 500)));
        // Equal as a pair, but the zero axis has no limit at all.
        assert!(!is_one_size(size(320, 0), size(320, 0)));
        assert!(!is_one_size(size(0, 500), size(0, 500)));
        // A limit on one side only.
        assert!(!is_one_size(size(320, 500), size(320, 0)));
    }

    #[test]
    fn a_window_without_both_limits_is_not_one_size() {
        assert!(!is_one_size(None, None));
        assert!(!is_one_size(size(320, 500), None));
        assert!(!is_one_size(None, size(320, 500)));
    }

    #[test]
    fn a_window_of_one_size_leaves_a_stack_but_makes_none() {
        assert!(!can_toggle_stacking(false, true));
        assert!(can_toggle_stacking(true, true));
        assert!(can_toggle_stacking(false, false));
        assert!(can_toggle_stacking(true, false));
    }
}
